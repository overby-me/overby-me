//! `src/shared/crypto-util.c`: keys, certificates, digests and key derivation, with libcrypto loaded at run time.

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void};
use std::fmt;
use std::marker::PhantomData;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use nix::fcntl::AT_FDCWD;
use sd_basic::ask_password_api::{AskPasswordFlags, AskPasswordRequest, ask_password_auto};
use sd_basic::dlfcn_util::{Library, load_once};
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::hexdecoct::hexmem;
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::memory_util::Erased;
use sd_basic::random_util::crypto_random_bytes;
use sd_basic::sha256::{SHA256_DIGEST_SIZE, sha256_direct};
use sd_basic::time::Usec;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno, log_full,
    log_full_errno_field,
};

use crate::log_error_synthetic;

pub const X509_FINGERPRINT_SIZE: usize = SHA256_DIGEST_SIZE;

/// The types of [`Pkey::base_id()`]
pub const EVP_PKEY_RSA: i32 = 6;
pub const EVP_PKEY_EC: i32 = 408;

const NID_UNDEF: i32 = 0;
pub const NID_X9_62_PRIME256V1: i32 = 415;
pub const NID_SECP384R1: i32 = 715;
pub const NID_SECP521R1: i32 = 716;
pub const NID_SM2: i32 = 1172;

const EVP_PKEY_PUBLIC_KEY: c_int = 0x02 | 0x04 | 0x80;
const RSA_PKCS1_OAEP_PADDING: c_int = 4;
const RSA_PKCS1_PSS_PADDING: c_int = 6;
/// As long as the digest
const RSA_PSS_SALTLEN_DIGEST: c_int = -1;
const POINT_CONVERSION_COMPRESSED: c_uint = 2;
const POINT_CONVERSION_UNCOMPRESSED: c_uint = 4;
const BIO_CTRL_INFO: c_int = 3;
const EVP_R_INVALID_DIGEST: c_ulong = 152;

const OSSL_STORE_INFO_PKEY: c_int = 4;
const OSSL_STORE_INFO_CERT: c_int = 5;
const UIT_PROMPT: c_int = 1;

const PKCS7_FLAGS: c_int = PKCS7_DETACHED | PKCS7_NOATTR | PKCS7_BINARY | PKCS7_NOSMIMECAP;
const PKCS7_DETACHED: c_int = 0x40;
const PKCS7_BINARY: c_int = 0x80;
const PKCS7_NOATTR: c_int = 0x100;
const PKCS7_NOSMIMECAP: c_int = 0x200;

type ToDer<T> = unsafe extern "C" fn(*const T, *mut *mut c_uchar) -> c_int;
type ReadPem<T> = unsafe extern "C" fn(*mut BIO, *mut *mut T, *const c_void, *mut c_void) -> *mut T;

type GetFromStore<T> = unsafe extern "C" fn(*const OSSL_STORE_INFO) -> *mut T;

#[allow(clippy::upper_case_acronyms)]
enum ENGINE {}
#[allow(non_camel_case_types, clippy::upper_case_acronyms)]
enum X509_NAME {}
#[allow(clippy::upper_case_acronyms)]
enum UI {}
#[allow(non_camel_case_types)]
enum UI_METHOD {}
#[allow(non_camel_case_types)]
enum UI_STRING {}

/// A type of the library, with the function that frees an object of it.
trait Object {
    /// # Safety
    /// The object is the caller's, who does not use it again.
    unsafe fn free(lib: &LibCrypto, p: *mut Self);
}

macro_rules! objects {
    ($($name:ident: $free:ident),+ $(,)?) => { $(
        #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
        enum $name {}

        impl Object for $name {
            unsafe fn free(lib: &LibCrypto, p: *mut Self) {
                // SAFETY: the function is the one for this type.
                unsafe { (lib.$free)(p) };
            }
        }
    )+ };
}

objects! {
    BIGNUM: BN_free,
    BIO: BIO_free,
    EC_GROUP: EC_GROUP_free,
    EC_POINT: EC_POINT_free,
    EVP_CIPHER: EVP_CIPHER_free,
    EVP_CIPHER_CTX: EVP_CIPHER_CTX_free,
    EVP_KDF: EVP_KDF_free,
    EVP_KDF_CTX: EVP_KDF_CTX_free,
    EVP_MAC: EVP_MAC_free,
    EVP_MAC_CTX: EVP_MAC_CTX_free,
    EVP_MD: EVP_MD_free,
    EVP_MD_CTX: EVP_MD_CTX_free,
    EVP_PKEY: EVP_PKEY_free,
    EVP_PKEY_CTX: EVP_PKEY_CTX_free,
    OSSL_PARAM: OSSL_PARAM_free,
    OSSL_PARAM_BLD: OSSL_PARAM_BLD_free,
    OSSL_STORE_CTX: OSSL_STORE_close,
    OSSL_STORE_INFO: OSSL_STORE_INFO_free,
    PKCS7: PKCS7_free,
    X509_st: X509_free,
}

/// A struct of functions that `load()` looks up. Without one of the optional ones it is `None`, and without
/// one of a group the whole group is.
macro_rules! symbol_table {
    (struct $name:ident { $($symbol:ident: $type:ty),+ $(,)? }
        $(optional { $($optional:ident: $optional_type:ty),+ $(,)? })?
        $(groups { $($group:ident: $group_type:ident),+ $(,)? })?
    ) => {
        #[allow(non_snake_case)]
        struct $name {
            $($symbol: $type,)+
            $($($optional: Option<$optional_type>,)+)?
            $($($group: Option<$group_type>,)+)?
        }

        impl $name {
            fn load(library: &Library) -> Result<Self> {
                Ok(Self {
                    $($symbol: {
                        let p = library.symbol(stringify!($symbol), LOG_DEBUG)?;
                        // SAFETY: the declaration is that of the library's header.
                        unsafe { std::mem::transmute::<*mut c_void, $type>(p) }
                    },)+
                    $($($optional: library.symbol(stringify!($optional), LOG_DEBUG).ok().map(|p| {
                        // SAFETY: as above.
                        unsafe { std::mem::transmute::<*mut c_void, $optional_type>(p) }
                    }),)+)?
                    $($($group: $group_type::load(library).ok(),)+)?
                })
            }
        }
    };
}

symbol_table! {
    struct EngineFunctions {
        ENGINE_by_id: unsafe extern "C" fn(*const c_char) -> *mut ENGINE,
        ENGINE_free: unsafe extern "C" fn(*mut ENGINE) -> c_int,
        ENGINE_init: unsafe extern "C" fn(*mut ENGINE) -> c_int,
        ENGINE_load_private_key: unsafe extern "C" fn(
            *mut ENGINE, *const c_char, *mut UI_METHOD, *mut c_void) -> *mut EVP_PKEY,
    }
}

type UiReader = unsafe extern "C" fn(*mut UI, *mut UI_STRING) -> c_int;

symbol_table! {
    struct UiFunctions {
        UI_OpenSSL: unsafe extern "C" fn() -> *mut UI_METHOD,
        UI_create_method: unsafe extern "C" fn(*const c_char) -> *mut UI_METHOD,
        UI_destroy_method: unsafe extern "C" fn(*mut UI_METHOD),
        UI_get0_output_string: unsafe extern "C" fn(*mut UI_STRING) -> *const c_char,
        UI_get_default_method: unsafe extern "C" fn() -> *const UI_METHOD,
        UI_get_method: unsafe extern "C" fn(*mut UI) -> *const UI_METHOD,
        UI_get_string_type: unsafe extern "C" fn(*mut UI_STRING) -> c_int,
        UI_method_get_ex_data: unsafe extern "C" fn(*const UI_METHOD, c_int) -> *const c_void,
        UI_method_get_reader: unsafe extern "C" fn(*const UI_METHOD) -> Option<UiReader>,
        UI_method_set_ex_data: unsafe extern "C" fn(*mut UI_METHOD, c_int, *mut c_void) -> c_int,
        UI_method_set_reader: unsafe extern "C" fn(*mut UI_METHOD, Option<UiReader>) -> c_int,
        UI_set_default_method: unsafe extern "C" fn(*const UI_METHOD),
        UI_set_result: unsafe extern "C" fn(*mut UI, *mut UI_STRING, *const c_char) -> c_int,
    }
}

// Pointers to an OSSL_LIB_CTX or ENGINE are always NULL in these functions, and declared as c_void.
symbol_table! {
    struct LibCrypto {
        BIO_ctrl: unsafe extern "C" fn(*mut BIO, c_int, c_long, *mut c_void) -> c_long,
        BIO_free: unsafe extern "C" fn(*mut BIO) -> c_int,
        BIO_new: unsafe extern "C" fn(*const c_void) -> *mut BIO,
        BIO_new_mem_buf: unsafe extern "C" fn(*const c_void, c_int) -> *mut BIO,
        BIO_s_mem: unsafe extern "C" fn() -> *const c_void,
        BN_bin2bn: unsafe extern "C" fn(*const c_uchar, c_int, *mut BIGNUM) -> *mut BIGNUM,
        BN_bn2bin: unsafe extern "C" fn(*const BIGNUM, *mut c_uchar) -> c_int,
        BN_bn2binpad: unsafe extern "C" fn(*const BIGNUM, *mut c_uchar, c_int) -> c_int,
        BN_free: unsafe extern "C" fn(*mut BIGNUM),
        BN_num_bits: unsafe extern "C" fn(*const BIGNUM) -> c_int,
        CRYPTO_free: unsafe extern "C" fn(*mut c_void, *const c_char, c_int),
        EC_GROUP_free: unsafe extern "C" fn(*mut EC_GROUP),
        EC_GROUP_get_degree: unsafe extern "C" fn(*const EC_GROUP) -> c_int,
        EC_GROUP_new_by_curve_name: unsafe extern "C" fn(c_int) -> *mut EC_GROUP,
        EC_POINT_free: unsafe extern "C" fn(*mut EC_POINT),
        EC_POINT_new: unsafe extern "C" fn(*const EC_GROUP) -> *mut EC_POINT,
        EC_POINT_oct2point: unsafe extern "C" fn(
            *const EC_GROUP, *mut EC_POINT, *const c_uchar, usize, *mut c_void) -> c_int,
        EC_POINT_point2buf: unsafe extern "C" fn(
            *const EC_GROUP, *const EC_POINT, c_uint, *mut *mut c_uchar, *mut c_void) -> usize,
        EC_POINT_set_affine_coordinates: unsafe extern "C" fn(
            *const EC_GROUP, *mut EC_POINT, *const BIGNUM, *const BIGNUM, *mut c_void) -> c_int,
        ERR_clear_error: unsafe extern "C" fn(),
        ERR_error_string_n: unsafe extern "C" fn(c_ulong, *mut c_char, usize),
        ERR_get_error: unsafe extern "C" fn() -> c_ulong,
        ERR_peek_last_error: unsafe extern "C" fn() -> c_ulong,
        EVP_CIPHER_CTX_ctrl: unsafe extern "C" fn(*mut EVP_CIPHER_CTX, c_int, c_int, *mut c_void) -> c_int,
        EVP_CIPHER_CTX_free: unsafe extern "C" fn(*mut EVP_CIPHER_CTX),
        EVP_CIPHER_CTX_get_block_size: unsafe extern "C" fn(*const EVP_CIPHER_CTX) -> c_int,
        EVP_CIPHER_CTX_new: unsafe extern "C" fn() -> *mut EVP_CIPHER_CTX,
        EVP_CIPHER_fetch: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> *mut EVP_CIPHER,
        EVP_CIPHER_free: unsafe extern "C" fn(*mut EVP_CIPHER),
        EVP_CIPHER_get_iv_length: unsafe extern "C" fn(*const EVP_CIPHER) -> c_int,
        EVP_CIPHER_get_key_length: unsafe extern "C" fn(*const EVP_CIPHER) -> c_int,
        EVP_CipherFinal_ex: unsafe extern "C" fn(*mut EVP_CIPHER_CTX, *mut c_uchar, *mut c_int) -> c_int,
        EVP_CipherInit_ex: unsafe extern "C" fn(
            *mut EVP_CIPHER_CTX, *const EVP_CIPHER, *mut c_void, *const c_uchar, *const c_uchar, c_int) -> c_int,
        EVP_CipherUpdate: unsafe extern "C" fn(
            *mut EVP_CIPHER_CTX, *mut c_uchar, *mut c_int, *const c_uchar, c_int) -> c_int,
        EVP_DigestFinal_ex: unsafe extern "C" fn(*mut EVP_MD_CTX, *mut c_uchar, *mut c_uint) -> c_int,
        EVP_DigestInit_ex: unsafe extern "C" fn(*mut EVP_MD_CTX, *const EVP_MD, *mut c_void) -> c_int,
        EVP_DigestSign: unsafe extern "C" fn(
            *mut EVP_MD_CTX, *mut c_uchar, *mut usize, *const c_uchar, usize) -> c_int,
        EVP_DigestSignInit: unsafe extern "C" fn(
            *mut EVP_MD_CTX, *mut *mut EVP_PKEY_CTX, *const EVP_MD, *mut c_void, *mut EVP_PKEY) -> c_int,
        EVP_DigestUpdate: unsafe extern "C" fn(*mut EVP_MD_CTX, *const c_void, usize) -> c_int,
        EVP_DigestVerify: unsafe extern "C" fn(
            *mut EVP_MD_CTX, *const c_uchar, usize, *const c_uchar, usize) -> c_int,
        EVP_DigestVerifyInit: unsafe extern "C" fn(
            *mut EVP_MD_CTX, *mut *mut EVP_PKEY_CTX, *const EVP_MD, *mut c_void, *mut EVP_PKEY) -> c_int,
        EVP_EncryptFinal_ex: unsafe extern "C" fn(*mut EVP_CIPHER_CTX, *mut c_uchar, *mut c_int) -> c_int,
        EVP_EncryptInit: unsafe extern "C" fn(
            *mut EVP_CIPHER_CTX, *const EVP_CIPHER, *const c_uchar, *const c_uchar) -> c_int,
        EVP_EncryptUpdate: unsafe extern "C" fn(
            *mut EVP_CIPHER_CTX, *mut c_uchar, *mut c_int, *const c_uchar, c_int) -> c_int,
        EVP_KDF_CTX_free: unsafe extern "C" fn(*mut EVP_KDF_CTX),
        EVP_KDF_CTX_new: unsafe extern "C" fn(*mut EVP_KDF) -> *mut EVP_KDF_CTX,
        EVP_KDF_derive: unsafe extern "C" fn(*mut EVP_KDF_CTX, *mut c_uchar, usize, *const OSSL_PARAM) -> c_int,
        EVP_KDF_fetch: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> *mut EVP_KDF,
        EVP_KDF_free: unsafe extern "C" fn(*mut EVP_KDF),
        EVP_MAC_CTX_free: unsafe extern "C" fn(*mut EVP_MAC_CTX),
        EVP_MAC_CTX_get_mac_size: unsafe extern "C" fn(*mut EVP_MAC_CTX) -> usize,
        EVP_MAC_CTX_new: unsafe extern "C" fn(*mut EVP_MAC) -> *mut EVP_MAC_CTX,
        EVP_MAC_fetch: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> *mut EVP_MAC,
        EVP_MAC_final: unsafe extern "C" fn(*mut EVP_MAC_CTX, *mut c_uchar, *mut usize, usize) -> c_int,
        EVP_MAC_free: unsafe extern "C" fn(*mut EVP_MAC),
        EVP_MAC_init: unsafe extern "C" fn(*mut EVP_MAC_CTX, *const c_uchar, usize, *const OSSL_PARAM) -> c_int,
        EVP_MAC_update: unsafe extern "C" fn(*mut EVP_MAC_CTX, *const c_uchar, usize) -> c_int,
        EVP_MD_CTX_free: unsafe extern "C" fn(*mut EVP_MD_CTX),
        EVP_MD_CTX_new: unsafe extern "C" fn() -> *mut EVP_MD_CTX,
        EVP_MD_fetch: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> *mut EVP_MD,
        EVP_MD_free: unsafe extern "C" fn(*mut EVP_MD),
        EVP_MD_get_size: unsafe extern "C" fn(*const EVP_MD) -> c_int,
        EVP_PKEY_CTX_free: unsafe extern "C" fn(*mut EVP_PKEY_CTX),
        EVP_PKEY_CTX_new: unsafe extern "C" fn(*mut EVP_PKEY, *mut c_void) -> *mut EVP_PKEY_CTX,
        EVP_PKEY_CTX_new_from_name: unsafe extern "C" fn(
            *mut c_void, *const c_char, *const c_char) -> *mut EVP_PKEY_CTX,
        EVP_PKEY_CTX_new_id: unsafe extern "C" fn(c_int, *mut c_void) -> *mut EVP_PKEY_CTX,
        EVP_PKEY_CTX_set0_rsa_oaep_label: unsafe extern "C" fn(*mut EVP_PKEY_CTX, *mut c_void, c_int) -> c_int,
        EVP_PKEY_CTX_set_ec_paramgen_curve_nid: unsafe extern "C" fn(*mut EVP_PKEY_CTX, c_int) -> c_int,
        EVP_PKEY_CTX_set_rsa_oaep_md: unsafe extern "C" fn(*mut EVP_PKEY_CTX, *const EVP_MD) -> c_int,
        EVP_PKEY_CTX_set_rsa_padding: unsafe extern "C" fn(*mut EVP_PKEY_CTX, c_int) -> c_int,
        EVP_PKEY_CTX_set_rsa_pss_saltlen: unsafe extern "C" fn(*mut EVP_PKEY_CTX, c_int) -> c_int,
        EVP_PKEY_derive: unsafe extern "C" fn(*mut EVP_PKEY_CTX, *mut c_uchar, *mut usize) -> c_int,
        EVP_PKEY_derive_init: unsafe extern "C" fn(*mut EVP_PKEY_CTX) -> c_int,
        EVP_PKEY_derive_set_peer: unsafe extern "C" fn(*mut EVP_PKEY_CTX, *mut EVP_PKEY) -> c_int,
        EVP_PKEY_eq: unsafe extern "C" fn(*const EVP_PKEY, *const EVP_PKEY) -> c_int,
        EVP_PKEY_encrypt: unsafe extern "C" fn(
            *mut EVP_PKEY_CTX, *mut c_uchar, *mut usize, *const c_uchar, usize) -> c_int,
        EVP_PKEY_encrypt_init: unsafe extern "C" fn(*mut EVP_PKEY_CTX) -> c_int,
        EVP_PKEY_free: unsafe extern "C" fn(*mut EVP_PKEY),
        EVP_PKEY_fromdata: unsafe extern "C" fn(
            *mut EVP_PKEY_CTX, *mut *mut EVP_PKEY, c_int, *mut OSSL_PARAM) -> c_int,
        EVP_PKEY_fromdata_init: unsafe extern "C" fn(*mut EVP_PKEY_CTX) -> c_int,
        EVP_PKEY_get1_encoded_public_key: unsafe extern "C" fn(*mut EVP_PKEY, *mut *mut c_uchar) -> usize,
        EVP_PKEY_get_base_id: unsafe extern "C" fn(*const EVP_PKEY) -> c_int,
        EVP_PKEY_get_bits: unsafe extern "C" fn(*const EVP_PKEY) -> c_int,
        EVP_PKEY_get_bn_param: unsafe extern "C" fn(*const EVP_PKEY, *const c_char, *mut *mut BIGNUM) -> c_int,
        EVP_PKEY_get_group_name: unsafe extern "C" fn(*const EVP_PKEY, *mut c_char, usize, *mut usize) -> c_int,
        EVP_PKEY_get_utf8_string_param: unsafe extern "C" fn(
            *const EVP_PKEY, *const c_char, *mut c_char, usize, *mut usize) -> c_int,
        EVP_PKEY_keygen: unsafe extern "C" fn(*mut EVP_PKEY_CTX, *mut *mut EVP_PKEY) -> c_int,
        EVP_PKEY_keygen_init: unsafe extern "C" fn(*mut EVP_PKEY_CTX) -> c_int,
        OBJ_nid2sn: unsafe extern "C" fn(c_int) -> *const c_char,
        OBJ_sn2nid: unsafe extern "C" fn(*const c_char) -> c_int,
        OSSL_EC_curve_nid2name: unsafe extern "C" fn(c_int) -> *const c_char,
        OSSL_PARAM_BLD_free: unsafe extern "C" fn(*mut OSSL_PARAM_BLD),
        OSSL_PARAM_BLD_new: unsafe extern "C" fn() -> *mut OSSL_PARAM_BLD,
        OSSL_PARAM_BLD_push_BN: unsafe extern "C" fn(
            *mut OSSL_PARAM_BLD, *const c_char, *const BIGNUM) -> c_int,
        OSSL_PARAM_BLD_push_octet_string: unsafe extern "C" fn(
            *mut OSSL_PARAM_BLD, *const c_char, *const c_void, usize) -> c_int,
        OSSL_PARAM_BLD_push_uint: unsafe extern "C" fn(*mut OSSL_PARAM_BLD, *const c_char, c_uint) -> c_int,
        OSSL_PARAM_BLD_push_utf8_string: unsafe extern "C" fn(
            *mut OSSL_PARAM_BLD, *const c_char, *const c_char, usize) -> c_int,
        OSSL_PARAM_BLD_to_param: unsafe extern "C" fn(*mut OSSL_PARAM_BLD) -> *mut OSSL_PARAM,
        OSSL_PARAM_free: unsafe extern "C" fn(*mut OSSL_PARAM),
        OSSL_PROVIDER_try_load: unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> *mut c_void,
        OSSL_STORE_INFO_free: unsafe extern "C" fn(*mut OSSL_STORE_INFO),
        OSSL_STORE_INFO_get1_CERT: GetFromStore<X509_st>,
        OSSL_STORE_INFO_get1_PKEY: GetFromStore<EVP_PKEY>,
        OSSL_STORE_close: unsafe extern "C" fn(*mut OSSL_STORE_CTX) -> c_int,
        OSSL_STORE_expect: unsafe extern "C" fn(*mut OSSL_STORE_CTX, c_int) -> c_int,
        OSSL_STORE_load: unsafe extern "C" fn(*mut OSSL_STORE_CTX) -> *mut OSSL_STORE_INFO,
        OSSL_STORE_open: unsafe extern "C" fn(
            *const c_char, *const UI_METHOD, *mut c_void, *const c_void, *mut c_void) -> *mut OSSL_STORE_CTX,
        PEM_read_bio_PUBKEY: ReadPem<EVP_PKEY>,
        PEM_read_bio_PrivateKey: ReadPem<EVP_PKEY>,
        PEM_read_bio_X509: ReadPem<X509_st>,
        PEM_write_bio_PUBKEY: unsafe extern "C" fn(*mut BIO, *const EVP_PKEY) -> c_int,
        PEM_write_bio_PrivateKey: unsafe extern "C" fn(
            *mut BIO, *const EVP_PKEY, *const c_void, *const c_uchar, c_int, *const c_void, *mut c_void) -> c_int,
        PKCS7_free: unsafe extern "C" fn(*mut PKCS7),
        PKCS7_sign: unsafe extern "C" fn(
            *mut X509_st, *mut EVP_PKEY, *mut c_void, *mut BIO, c_int) -> *mut PKCS7,
        PKCS5_PBKDF2_HMAC: unsafe extern "C" fn(
            *const c_char, c_int, *const c_uchar, c_int, c_int, *const EVP_MD, c_int, *mut c_uchar) -> c_int,
        X509_NAME_oneline: unsafe extern "C" fn(*const X509_NAME, *mut c_char, c_int) -> *mut c_char,
        X509_free: unsafe extern "C" fn(*mut X509_st),
        X509_get_pubkey: unsafe extern "C" fn(*mut X509_st) -> *mut EVP_PKEY,
        X509_verify: unsafe extern "C" fn(*mut X509_st, *mut EVP_PKEY) -> c_int,
        X509_get_subject_name: unsafe extern "C" fn(*const X509_st) -> *const X509_NAME,
        d2i_ECPKParameters: unsafe extern "C" fn(
            *mut *mut EC_GROUP, *mut *const c_uchar, c_long) -> *mut EC_GROUP,
        d2i_PUBKEY: unsafe extern "C" fn(*mut *mut EVP_PKEY, *mut *const c_uchar, c_long) -> *mut EVP_PKEY,
        d2i_X509: unsafe extern "C" fn(*mut *mut X509_st, *mut *const c_uchar, c_long) -> *mut X509_st,
        i2d_PKCS7: ToDer<PKCS7>,
        i2d_PUBKEY: ToDer<EVP_PKEY>,
        i2d_PublicKey: ToDer<EVP_PKEY>,
        i2d_X509: ToDer<X509_st>,
    }
    optional {
        // OpenSSL >= 3.2. Without them kdf_argon2id_derive() uses no threads.
        OSSL_get_max_threads: unsafe extern "C" fn(*mut c_void) -> u64,
        OSSL_set_max_threads: unsafe extern "C" fn(*mut c_void, u64) -> c_int,
    }
    groups {
        // Not in OpenSSL 4
        engine: EngineFunctions,
        // Not in a libcrypto that was built without it
        ui: UiFunctions,
    }
}

fn libcrypto(log_level: i32) -> Result<&'static LibCrypto> {
    sd_basic::dlopen_note!("libcrypto.so.4", suggested);
    static CELL: OnceLock<LibCrypto> = OnceLock::new();
    load_once(&CELL, || {
        ["libcrypto.so.4", "libcrypto.so.3"]
            .iter()
            .find_map(|soname| {
                Library::open_verbose(soname, LOG_DEBUG)
                    .and_then(|library| LibCrypto::load(&library))
                    .ok()
            })
            .ok_or_else(|| {
                log_full_errno_field!(
                    log_level,
                    Errno::EOPNOTSUPP,
                    "Neither libcrypto.so.4 nor libcrypto.so.3 could be loaded"
                )
            })
    })
}

/// `EOPNOTSUPP` if there is no libcrypto. All functions of this module do this themselves; a program calls
/// it before `block_dlopen()`, or to have the failure logged at a level of its choice.
pub fn dlopen_libcrypto(log_level: i32) -> Result {
    libcrypto(log_level).map(drop)
}

/// Whether there is a libcrypto that [`kdf_argon2id_derive()`] works with.
pub fn dlopen_libcrypto_has_argon2id() -> bool {
    let Ok(lib) = libcrypto(LOG_DEBUG) else {
        return false;
    };
    // SAFETY: the name is a string, and NULL stands for the default context and no properties.
    let kdf = unsafe { (lib.EVP_KDF_fetch)(null_mut(), c"ARGON2ID".as_ptr(), null()) };
    // SAFETY: the reference is ours, and NULL is allowed.
    unsafe { (lib.EVP_KDF_free)(kdf) };
    !kdf.is_null()
}

fn err_get_reason(e: c_ulong) -> c_ulong {
    const ERR_REASON_MASK: c_ulong = 0x7f_ffff;
    if e & ERR_SYSTEM_FLAG != 0 {
        e & !ERR_SYSTEM_FLAG
    } else {
        e & ERR_REASON_MASK
    }
}

const ERR_SYSTEM_FLAG: c_ulong = 0x8000_0000;

fn openssl_to_errno(e: c_ulong) -> Errno {
    const ERR_RFLAG_COMMON: c_ulong = 2 << 18;
    const ERR_R_FATAL: c_ulong = 3 << 18;
    const MALLOC_FAILURE: c_ulong = 256 | ERR_R_FATAL;
    const PASSED_NULL_PARAMETER: c_ulong = 258 | ERR_R_FATAL;
    const DISABLED: c_ulong = 260 | ERR_R_FATAL;
    const PASSED_INVALID_ARGUMENT: c_ulong = 262 | ERR_RFLAG_COMMON;
    const INTERRUPTED_OR_CANCELLED: c_ulong = 265 | ERR_RFLAG_COMMON;
    const NESTED_ASN1_ERROR: c_ulong = 266 | ERR_RFLAG_COMMON;
    const MISSING_ASN1_EOS: c_ulong = 267 | ERR_RFLAG_COMMON;
    const UNSUPPORTED: c_ulong = 268 | ERR_RFLAG_COMMON;
    const FETCH_FAILED: c_ulong = 269 | ERR_RFLAG_COMMON;
    const INVALID_PROPERTY_DEFINITION: c_ulong = 270 | ERR_RFLAG_COMMON;

    let reason = err_get_reason(e);
    if e & ERR_SYSTEM_FLAG != 0 {
        return if reason == 0 {
            Errno::ENOTRECOVERABLE
        } else {
            Errno::from_raw(reason as i32)
        };
    }
    match reason {
        MALLOC_FAILURE => Errno::ENOMEM,
        PASSED_NULL_PARAMETER | PASSED_INVALID_ARGUMENT | INVALID_PROPERTY_DEFINITION => {
            Errno::EINVAL
        }
        UNSUPPORTED | FETCH_FAILED | DISABLED => Errno::EOPNOTSUPP,
        NESTED_ASN1_ERROR | MISSING_ASN1_EOS => Errno::EBADMSG,
        INTERRUPTED_OR_CANCELLED => Errno::EINTR,
        _ => Errno::ENOTRECOVERABLE,
    }
}

/// Logs all errors of the library. The first specific one, which is the deepest, is returned.
fn log_openssl_errors(lib: &LibCrypto, level: i32, prefix: fmt::Arguments<'_>) -> Errno {
    let mut ret = None;
    loop {
        // SAFETY: the function takes no arguments.
        let e = unsafe { (lib.ERR_get_error)() };
        if e == 0 {
            break;
        }
        let mut buf = [0; 512];
        // SAFETY: the library writes no more than the size of the buffer.
        unsafe { (lib.ERR_error_string_n)(e, buf.as_mut_ptr(), buf.len()) };
        // SAFETY: the text ends with a NUL even if it had to be cut off.
        let text = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy();
        log_full!(level, "{prefix}: {text}");
        let translated = openssl_to_errno(e);
        if matches!(ret, None | Some(Errno::ENOTRECOVERABLE)) {
            ret = Some(translated);
        }
    }
    ret.unwrap_or_else(|| {
        log_full!(level, "{prefix}: No OpenSSL errors.");
        Errno::ENOTRECOVERABLE
    })
}

/// An object that is ours. It is never NULL, and valid until this is dropped.
struct Owned<T: Object> {
    p: *mut T,
    lib: &'static LibCrypto,
}

impl<T: Object> Drop for Owned<T> {
    fn drop(&mut self) {
        // SAFETY: nobody else owns the object.
        unsafe { T::free(self.lib, self.p) };
    }
}

impl LibCrypto {
    /// Takes over an object that a function of the library returned, NULL if it failed.
    fn own<T: Object>(&'static self, p: *mut T, what: impl fmt::Display) -> Result<Owned<T>> {
        self.check(!p.is_null(), what)?;
        Ok(Owned { p, lib: self })
    }

    fn check(&self, success: bool, what: impl fmt::Display) -> Result {
        if success {
            Ok(())
        } else {
            Err(log_openssl_errors(self, LOG_DEBUG, format_args!("{what}")))
        }
    }

    /// Forgets failures that are no errors, so that they are not taken for the reason of the next one.
    fn clear_errors(&self) {
        // SAFETY: the function takes no arguments, and each thread has errors of its own.
        unsafe { (self.ERR_clear_error)() };
    }

    /// # Safety
    /// `p` is NULL or a buffer of this size from the library, which is freed.
    unsafe fn take_buffer(&self, p: *mut c_uchar, size: usize) -> Vec<u8> {
        if p.is_null() {
            return Vec::new();
        }
        // SAFETY: the caller guarantees the size, and nobody else has the buffer.
        let v = unsafe { std::slice::from_raw_parts(p, size) }.to_vec();
        // SAFETY: the library has allocated the buffer, and the caller leaves it to us.
        unsafe { (self.CRYPTO_free)(p.cast(), c"".as_ptr(), 0) };
        v
    }
}

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_e| Errno::EINVAL)
}

fn int_len(data: &[u8]) -> Result<c_int> {
    c_int::try_from(data.len()).map_err(|_e| Errno::E2BIG)
}

/// Parameters under construction. The library copies what they point to only in `build()`.
struct Params<'a> {
    bld: Owned<OSSL_PARAM_BLD>,
    data: PhantomData<&'a [u8]>,
}

// The functions take &mut to keep the compiler from shortening 'a.
impl<'a> Params<'a> {
    fn new(lib: &'static LibCrypto) -> Result<Self> {
        // SAFETY: the function takes no arguments.
        let p = unsafe { (lib.OSSL_PARAM_BLD_new)() };
        Ok(Self {
            bld: lib.own(p, "Failed to create new OSSL_PARAM_BLD")?,
            data: PhantomData,
        })
    }

    fn utf8(&mut self, key: &'static CStr, value: &'a CStr, what: &str) -> Result {
        let lib = self.bld.lib;
        // SAFETY: both are strings that outlive the builder.
        let r = unsafe {
            (lib.OSSL_PARAM_BLD_push_utf8_string)(self.bld.p, key.as_ptr(), value.as_ptr(), 0)
        };
        lib.check(r != 0, what)
    }

    fn octets(&mut self, key: &'static CStr, value: &'a [u8], what: &str) -> Result {
        let lib = self.bld.lib;
        // SAFETY: the value outlives the builder.
        let r = unsafe {
            (lib.OSSL_PARAM_BLD_push_octet_string)(
                self.bld.p,
                key.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
            )
        };
        lib.check(r != 0, what)
    }

    fn uint(&mut self, key: &'static CStr, value: u32, what: &str) -> Result {
        let lib = self.bld.lib;
        // SAFETY: the builder is valid.
        let r = unsafe { (lib.OSSL_PARAM_BLD_push_uint)(self.bld.p, key.as_ptr(), value) };
        lib.check(r != 0, what)
    }

    fn bn(&mut self, key: &'static CStr, value: &'a Owned<BIGNUM>, what: &str) -> Result {
        let lib = self.bld.lib;
        // SAFETY: the number outlives the builder.
        let r = unsafe { (lib.OSSL_PARAM_BLD_push_BN)(self.bld.p, key.as_ptr(), value.p) };
        lib.check(r != 0, what)
    }

    fn build(self, what: &str) -> Result<Owned<OSSL_PARAM>> {
        let lib = self.bld.lib;
        // SAFETY: all values are still there.
        lib.own(unsafe { (lib.OSSL_PARAM_BLD_to_param)(self.bld.p) }, what)
    }
}

/// A public key, or a private one, which includes the public one. If a token has it, somebody may have to
/// enter its PIN when the key is used, so that the user interface is there as long as the key.
pub struct Pkey(Owned<EVP_PKEY>, #[allow(dead_code)] Option<AskPasswordUi>);

pub type PrivateKey = Pkey;

impl Pkey {
    fn new(key: Owned<EVP_PKEY>) -> Self {
        Self(key, None)
    }

    /// `EVP_PKEY_get_base_id()`: [`EVP_PKEY_RSA`], [`EVP_PKEY_EC`] or something else
    pub fn base_id(&self) -> i32 {
        // SAFETY: the key is valid.
        unsafe { (self.0.lib.EVP_PKEY_get_base_id)(self.0.p) }
    }

    pub fn bits(&self) -> u32 {
        // SAFETY: the key is valid.
        let bits = unsafe { (self.0.lib.EVP_PKEY_get_bits)(self.0.p) };
        u32::try_from(bits).unwrap_or_default()
    }

    /// The public part in DER, as in a certificate (SubjectPublicKeyInfo)
    pub fn public_to_der(&self) -> Result<Vec<u8>> {
        to_der(
            &self.0,
            self.0.lib.i2d_PUBKEY,
            LOG_DEBUG,
            "Unable to convert public key to DER format",
        )
    }
}

/// How the digest is padded before a RSA key signs it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RsaPadding {
    Pkcs1,
    /// With a salt that is as long as the digest
    Pss,
}

impl RsaPadding {
    /// # Safety
    ///
    /// `ctx` is the context of a signature with a RSA key.
    unsafe fn set(self, lib: &LibCrypto, ctx: *mut EVP_PKEY_CTX) -> Result {
        if self == Self::Pss {
            // SAFETY: see above.
            let r = unsafe { (lib.EVP_PKEY_CTX_set_rsa_padding)(ctx, RSA_PKCS1_PSS_PADDING) };
            lib.check(r > 0, "Failed to set RSA padding")?;
            // SAFETY: see above.
            let r = unsafe { (lib.EVP_PKEY_CTX_set_rsa_pss_saltlen)(ctx, RSA_PSS_SALTLEN_DIGEST) };
            lib.check(r > 0, "Failed to set the length of the salt")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Pkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Pkey({})", nid_name(self.0.lib, self.base_id()))
    }
}

pub struct X509(Owned<X509_st>);

impl fmt::Debug for X509 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("X509")
    }
}

fn nid_name(lib: &LibCrypto, nid: c_int) -> String {
    // SAFETY: the function takes any number.
    let name = unsafe { (lib.OBJ_nid2sn)(nid) };
    if name.is_null() {
        return "(null)".into();
    }
    // SAFETY: the names are constant strings of the library, which is never unloaded.
    unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned()
}

pub fn openssl_pubkey_from_pem(pem: &[u8]) -> Result<Pkey> {
    let lib = libcrypto(LOG_DEBUG)?;
    let p = read_pem(lib, pem, lib.PEM_read_bio_PUBKEY)?;
    lib.own(p, "Failed to parse PEM").map(Pkey::new)
}

/// What `write` puts into a BIO
fn write_pem(
    lib: &'static LibCrypto,
    what: &str,
    write: impl FnOnce(*mut BIO) -> c_int,
) -> Result<Vec<u8>> {
    // SAFETY: the function takes no arguments.
    let method = unsafe { (lib.BIO_s_mem)() };
    // SAFETY: the method is a constant of the library.
    let bio = unsafe { (lib.BIO_new)(method) };
    let bio = lib.own(bio, "Failed to create new BIO")?;
    lib.check(write(bio.p) > 0, what)?;
    let mut data: *const u8 = null();
    // SAFETY: a pointer to a pointer is what this command wants, and the BIO is one in memory, which knows it.
    let size = unsafe { (lib.BIO_ctrl)(bio.p, BIO_CTRL_INFO, 0, (&raw mut data).cast()) };
    if data.is_null() || size < 0 {
        return Err(Errno::ENOMEM);
    }
    // SAFETY: the BIO has so many bytes there, and neither changes nor goes away before they are copied.
    Ok(unsafe { std::slice::from_raw_parts(data, size as usize) }.to_vec())
}

pub fn openssl_pubkey_to_pem(pkey: &Pkey) -> Result<String> {
    let lib = pkey.0.lib;
    // SAFETY: the BIO is valid while write_pem() calls this, and the key is anyway.
    let pem = write_pem(
        lib,
        "Failed to write public key in PEM format",
        |bio| unsafe { (lib.PEM_write_bio_PUBKEY)(bio, pkey.0.p) },
    )?;
    String::from_utf8(pem).map_err(|_e| Errno::EBADMSG)
}

impl Pkey {
    /// A new private key. Fails with a message at error level.
    pub fn generate_ed25519() -> Result<Self> {
        const EVP_PKEY_ED25519: c_int = 1087;
        let lib = libcrypto(LOG_DEBUG)?;
        let failed = |what: &str| log_error_synthetic!(Errno::EIO, "{what}");
        // SAFETY: the function takes any number, and NULL stands for no engine.
        let p = unsafe { (lib.EVP_PKEY_CTX_new_id)(EVP_PKEY_ED25519, null_mut()) };
        if p.is_null() {
            return Err(failed("Failed to allocate Ed25519 key generation context."));
        }
        let ctx = Owned { p, lib };
        // SAFETY: the context is valid.
        if unsafe { (lib.EVP_PKEY_keygen_init)(ctx.p) } <= 0 {
            return Err(failed(
                "Failed to initialize Ed25519 key generation context.",
            ));
        }
        let mut pkey = null_mut();
        // SAFETY: the context is valid, and NULL has the library make a new key.
        if unsafe { (lib.EVP_PKEY_keygen)(ctx.p, &raw mut pkey) } <= 0 {
            return Err(failed("Failed to generate Ed25519 key pair."));
        }
        Ok(Self::new(Owned { p: pkey, lib }))
    }

    /// The private key in a PEM file with these contents, `None` if there is none.
    pub fn from_pem(pem: &[u8]) -> Result<Option<Self>> {
        let lib = libcrypto(LOG_DEBUG)?;
        let p = read_pem(lib, pem, lib.PEM_read_bio_PrivateKey)?;
        Ok((!p.is_null()).then(|| Self::new(Owned { p, lib })))
    }

    /// The private key, not encrypted.
    pub fn to_pem(&self) -> Result<Vec<u8>> {
        let lib = self.0.lib;
        // SAFETY: the BIO is valid while write_pem() calls this, and the key is anyway. NULL stands for no cipher.
        write_pem(
            lib,
            "Failed to write private key in PEM format",
            |bio| unsafe {
                (lib.PEM_write_bio_PrivateKey)(bio, self.0.p, null(), null(), 0, null(), null_mut())
            },
        )
    }
}

fn fetch_digest(lib: &'static LibCrypto, digest_alg: &str) -> Result<Owned<EVP_MD>> {
    let name = cstring(digest_alg)?;
    // SAFETY: the name is a string.
    let p = unsafe { (lib.EVP_MD_fetch)(null_mut(), name.as_ptr(), null()) };
    if p.is_null() {
        log_debug!("Digest algorithm '{digest_alg}' not supported.");
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(Owned { p, lib })
}

fn digest_size(md: &Owned<EVP_MD>) -> Result<usize> {
    // SAFETY: the digest is valid.
    match usize::try_from(unsafe { (md.lib.EVP_MD_get_size)(md.p) }) {
        Ok(size) if size > 0 => Ok(size),
        _ => Err(log_openssl_errors(
            md.lib,
            LOG_DEBUG,
            format_args!("Failed to get Digest size"),
        )),
    }
}

/// How many bytes the digest has, `EOPNOTSUPP` if the algorithm is not known. Not for algorithms whose
/// size varies, like shake128.
pub fn openssl_digest_size(digest_alg: &str) -> Result<usize> {
    digest_size(&fetch_digest(libcrypto(LOG_DEBUG)?, digest_alg)?)
}

fn md_ctx_new(lib: &'static LibCrypto) -> Result<Owned<EVP_MD_CTX>> {
    // SAFETY: the function takes no arguments.
    let ctx = unsafe { (lib.EVP_MD_CTX_new)() };
    lib.own(ctx, "Failed to create new EVP_MD_CTX")
}

/// An `EVP_MD_CTX`, for the digest of data that comes in pieces.
pub struct DigestContext {
    ctx: Owned<EVP_MD_CTX>,
    size: usize,
}

impl DigestContext {
    /// `EOPNOTSUPP` if the algorithm is not known.
    pub fn new(digest_alg: &str) -> Result<Self> {
        let lib = libcrypto(LOG_DEBUG)?;
        let md = fetch_digest(lib, digest_alg)?;
        let ctx = md_ctx_new(lib)?;
        // SAFETY: the context and the digest, to which the context keeps a reference, are valid. NULL stands for no engine.
        let r = unsafe { (lib.EVP_DigestInit_ex)(ctx.p, md.p, null_mut()) };
        lib.check(r != 0, "Failed to initialize EVP_MD_CTX")?;
        let size = digest_size(&md)?;
        Ok(Self { ctx, size })
    }

    pub fn update(&mut self, data: &[u8]) -> Result {
        let lib = self.ctx.lib;
        // SAFETY: the context is valid, and the size is that of the slice.
        let r = unsafe { (lib.EVP_DigestUpdate)(self.ctx.p, data.as_ptr().cast(), data.len()) };
        lib.check(r != 0, "Failed to update Digest")
    }

    pub fn finish(self) -> Result<Vec<u8>> {
        let lib = self.ctx.lib;
        let mut buf = vec![0; self.size];
        let mut size = 0;
        // SAFETY: the context is valid, and the buffer has the size of its digest.
        let r = unsafe { (lib.EVP_DigestFinal_ex)(self.ctx.p, buf.as_mut_ptr(), &raw mut size) };
        lib.check(r != 0, "Failed to finalize Digest")?;
        buf.truncate(size as usize);
        Ok(buf)
    }
}

/// The digest of all of `data`, one after the other, `EOPNOTSUPP` if the algorithm is not known.
#[expect(
    clippy::missing_panics_doc,
    clippy::panic_in_result_fn,
    reason = "an assertion in C, too, which holds unless libcrypto contradicts itself"
)]
pub fn openssl_digest_many(digest_alg: &str, data: &[&[u8]]) -> Result<Vec<u8>> {
    let lib = libcrypto(LOG_DEBUG)?;
    let md = fetch_digest(lib, digest_alg)?;
    let ctx = md_ctx_new(lib)?;
    // SAFETY: the context and the digest are valid, and NULL stands for no engine.
    let r = unsafe { (lib.EVP_DigestInit_ex)(ctx.p, md.p, null_mut()) };
    lib.check(r != 0, "Failed to initialize EVP_MD_CTX")?;
    for d in data {
        // SAFETY: the context is valid, and the size is that of the slice.
        let r = unsafe { (lib.EVP_DigestUpdate)(ctx.p, d.as_ptr().cast(), d.len()) };
        lib.check(r != 0, "Failed to update Digest")?;
    }
    let mut buf = vec![0; digest_size(&md)?];
    let mut size = 0;
    // SAFETY: the context is valid, and the buffer has the size of its digest.
    let r = unsafe { (lib.EVP_DigestFinal_ex)(ctx.p, buf.as_mut_ptr(), &raw mut size) };
    lib.check(r != 0, "Failed to finalize Digest")?;
    assert_eq!(size as usize, buf.len(), "the digest has its usual size");
    Ok(buf)
}

pub fn openssl_digest(digest_alg: &str, data: &[u8]) -> Result<Vec<u8>> {
    openssl_digest_many(digest_alg, &[data])
}

/// The HMAC of all of `data`, one after the other, `EOPNOTSUPP` if the digest algorithm is not known.
#[expect(
    clippy::missing_panics_doc,
    clippy::panic_in_result_fn,
    reason = "an assertion in C, too, which holds unless libcrypto contradicts itself"
)]
pub fn openssl_hmac_many(digest_alg: &str, key: &[u8], data: &[&[u8]]) -> Result<Erased> {
    let lib = libcrypto(LOG_DEBUG)?;
    fetch_digest(lib, digest_alg)?;
    let digest = cstring(digest_alg)?;
    // SAFETY: the name is a string, and NULL stands for the default context and no properties.
    let mac = unsafe { (lib.EVP_MAC_fetch)(null_mut(), c"HMAC".as_ptr(), null()) };
    let mac = lib.own(mac, "Failed to create new EVP_MAC")?;
    // SAFETY: the algorithm is valid, and the context takes a reference of its own.
    let ctx = unsafe { (lib.EVP_MAC_CTX_new)(mac.p) };
    let ctx = lib.own(ctx, "Failed to create new EVP_MAC_CTX")?;
    let mut params = Params::new(lib)?;
    params.utf8(
        c"digest",
        &digest,
        "Failed to set HMAC OSSL_MAC_PARAM_DIGEST",
    )?;
    let params = params.build("Failed to build HMAC OSSL_PARAM")?;
    // SAFETY: the context and the parameters are valid, and the size is that of the key.
    let r = unsafe { (lib.EVP_MAC_init)(ctx.p, key.as_ptr(), key.len(), params.p) };
    lib.check(r != 0, "Failed to initialize EVP_MAC_CTX")?;
    for d in data {
        // SAFETY: the context is valid, and the size is that of the slice.
        let r = unsafe { (lib.EVP_MAC_update)(ctx.p, d.as_ptr(), d.len()) };
        lib.check(r != 0, "Failed to update HMAC")?;
    }
    // SAFETY: the context is valid.
    let digest_size = unsafe { (lib.EVP_MAC_CTX_get_mac_size)(ctx.p) };
    lib.check(digest_size != 0, "Failed to get HMAC digest size")?;
    let mut buf = Erased::from(vec![0; digest_size]);
    let mut size = 0;
    // SAFETY: the context is valid, and the last argument is the size of the buffer.
    let r = unsafe { (lib.EVP_MAC_final)(ctx.p, buf.as_mut_ptr(), &raw mut size, buf.len()) };
    lib.check(r != 0, "Failed to finalize HMAC")?;
    assert_eq!(size, digest_size, "the HMAC has its usual size");
    Ok(buf)
}

pub fn openssl_hmac(digest_alg: &str, key: &[u8], data: &[u8]) -> Result<Erased> {
    openssl_hmac_many(digest_alg, key, &[data])
}

/// Encrypts with the cipher `<alg>-<bits>-<mode>`, for example AES-128-CFB, `EOPNOTSUPP` if there is no
/// such cipher. Key and IV must not be shorter than it wants them, and an empty IV stands for zeros.
pub fn openssl_cipher_many(
    alg: &str,
    bits: usize,
    mode: &str,
    key: &[u8],
    iv: &[u8],
    data: &[&[u8]],
) -> Result<Vec<u8>> {
    let lib = libcrypto(LOG_DEBUG)?;
    let cipher_alg = format!("{alg}-{bits}-{mode}");
    let name = cstring(&cipher_alg)?;
    // SAFETY: the name is a string, and NULL stands for the default context and no properties.
    let cipher = unsafe { (lib.EVP_CIPHER_fetch)(null_mut(), name.as_ptr(), null()) };
    if cipher.is_null() {
        log_debug!("Cipher algorithm '{cipher_alg}' not supported.");
        return Err(Errno::EOPNOTSUPP);
    }
    let cipher = Owned { p: cipher, lib };
    let ctx = cipher_ctx_new(lib)?;

    let (key_length, iv_length) = cipher_lengths(&cipher);
    if key_length > key.len() {
        log_debug!("Not enough key bytes provided, require {key_length}");
        return Err(Errno::EINVAL);
    }
    let zero_iv = vec![0; iv_length];
    let iv = if iv.is_empty() { &zero_iv } else { iv };
    if iv_length > iv.len() {
        log_debug!("Not enough IV bytes provided, require {iv_length}");
        return Err(Errno::EINVAL);
    }

    // SAFETY: the context and the cipher are valid, and key and IV are as long as it needs them.
    let r = unsafe { (lib.EVP_EncryptInit)(ctx.p, cipher.p, key.as_ptr(), iv.as_ptr()) };
    lib.check(r != 0, "Failed to initialize EVP_CIPHER_CTX.")?;
    let block_size = cipher_block_size(&ctx);

    let mut buf = Vec::new();
    for d in data {
        let (start, mut size) = (buf.len(), 0);
        buf.resize(start + d.len() + block_size, 0);
        let (out, len) = (buf[start..].as_mut_ptr(), int_len(d)?);
        // SAFETY: the output is at most a block longer than the input, and there is room for that.
        let r = unsafe { (lib.EVP_EncryptUpdate)(ctx.p, out, &raw mut size, d.as_ptr(), len) };
        lib.check(r != 0, "Failed to update Cipher.")?;
        buf.truncate(start + size as usize);
    }
    let (start, mut size) = (buf.len(), 0);
    buf.resize(start + block_size, 0);
    // SAFETY: at most one block is left, and there is room for that.
    let r = unsafe { (lib.EVP_EncryptFinal_ex)(ctx.p, buf[start..].as_mut_ptr(), &raw mut size) };
    lib.check(r != 0, "Failed to finalize Cipher.")?;
    buf.truncate(start + size as usize);
    Ok(buf)
}

/// How long key and IV of a cipher are. The name is one like aes-256-xts, `EOPNOTSUPP` if there is no such cipher.
pub fn openssl_cipher_lengths(cipher: &str) -> Result<(usize, usize)> {
    fetch_cipher(libcrypto(LOG_DEBUG)?, cipher).map(|cipher| cipher_lengths(&cipher))
}

fn cipher_lengths(cipher: &Owned<EVP_CIPHER>) -> (usize, usize) {
    let lib = cipher.lib;
    // SAFETY: the cipher is valid.
    let key = unsafe { (lib.EVP_CIPHER_get_key_length)(cipher.p) };
    // SAFETY: the cipher is valid.
    let iv = unsafe { (lib.EVP_CIPHER_get_iv_length)(cipher.p) };
    (key as usize, iv as usize)
}

fn cipher_ctx_new(lib: &'static LibCrypto) -> Result<Owned<EVP_CIPHER_CTX>> {
    // SAFETY: the function takes no arguments.
    let ctx = unsafe { (lib.EVP_CIPHER_CTX_new)() };
    lib.own(ctx, "Failed to create new EVP_CIPHER_CTX")
}

fn cipher_block_size(ctx: &Owned<EVP_CIPHER_CTX>) -> usize {
    // SAFETY: the context is valid.
    unsafe { (ctx.lib.EVP_CIPHER_CTX_get_block_size)(ctx.p) as usize }
}

fn fetch_cipher(lib: &'static LibCrypto, cipher: &str) -> Result<Owned<EVP_CIPHER>> {
    let name = cstring(cipher)?;
    // SAFETY: the name is a string, and NULL stands for the default context and no properties.
    let p = unsafe { (lib.EVP_CIPHER_fetch)(null_mut(), name.as_ptr(), null()) };
    if p.is_null() {
        log_debug!("Cipher algorithm '{cipher}' not supported.");
        lib.clear_errors();
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(Owned { p, lib })
}

enum Direction<'a> {
    Encrypt { tag: Option<&'a mut [u8]> },
    Decrypt { tag: Option<&'a [u8]> },
}

/// `None` if the tag does not fit, or, for ciphers with padding, the padding.
fn openssl_crypt(
    cipher: &str,
    key: &[u8],
    iv: &[u8],
    data: &[u8],
    direction: Direction<'_>,
) -> Result<Option<Erased>> {
    const EVP_CTRL_AEAD_GET_TAG: c_int = 0x10;
    const EVP_CTRL_AEAD_SET_TAG: c_int = 0x11;

    let (key_length, iv_length) = openssl_cipher_lengths(cipher)?;
    if key.len() < key_length || iv.len() != iv_length {
        return Err(Errno::EINVAL);
    }
    let lib = libcrypto(LOG_DEBUG)?;
    let cipher = fetch_cipher(lib, cipher)?;
    let ctx = cipher_ctx_new(lib)?;
    let encrypt = matches!(direction, Direction::Encrypt { .. });
    // SAFETY: the context and the cipher are valid, key and IV are as long as it needs them, and NULL stands for
    // no engine.
    let r = unsafe {
        (lib.EVP_CipherInit_ex)(
            ctx.p,
            cipher.p,
            null_mut(),
            key.as_ptr(),
            iv.as_ptr(),
            encrypt.into(),
        )
    };
    lib.check(r == 1, "Failed to initialize EVP_CIPHER_CTX")?;
    if let Direction::Decrypt { tag: Some(tag) } = &direction {
        let (size, p) = (int_len(tag)?, tag.as_ptr().cast_mut().cast());
        // SAFETY: the size is that of the tag, which the library only reads.
        let r = unsafe { (lib.EVP_CIPHER_CTX_ctrl)(ctx.p, EVP_CTRL_AEAD_SET_TAG, size, p) };
        lib.check(r == 1, "Failed to set tag")?;
    }

    let size = int_len(data)?;
    let mut out = Erased::from(vec![0; data.len() + 2 * cipher_block_size(&ctx)]);
    let (mut n, mut m) = (0, 0);
    let p = out.as_mut_ptr();
    // SAFETY: the size is that of the data, and the output is at most a block longer.
    let r = unsafe { (lib.EVP_CipherUpdate)(ctx.p, p, &raw mut n, data.as_ptr(), size) };
    lib.check(r == 1, "Failed to update cipher")?;
    let p = out[n as usize..].as_mut_ptr();
    // SAFETY: at most one block is left, and there is room for that.
    if unsafe { (lib.EVP_CipherFinal_ex)(ctx.p, p, &raw mut m) } != 1 {
        if encrypt {
            return Err(log_openssl_errors(
                lib,
                LOG_DEBUG,
                format_args!("Failed to finalize cipher"),
            ));
        }
        lib.clear_errors();
        return Ok(None);
    }
    if let Direction::Encrypt { tag: Some(tag) } = direction {
        let (size, p) = (int_len(tag)?, tag.as_mut_ptr().cast());
        // SAFETY: the library writes as many bytes as the tag has.
        let r = unsafe { (lib.EVP_CIPHER_CTX_ctrl)(ctx.p, EVP_CTRL_AEAD_GET_TAG, size, p) };
        lib.check(r == 1, "Failed to retrieve tag")?;
    }
    Ok(Some(Erased::from(out[..(n + m) as usize].to_vec())))
}

/// Encrypts with a cipher of this name, see [`openssl_cipher_lengths()`]. A longer key is cut off.
pub fn openssl_encrypt(cipher: &str, key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    let r = openssl_crypt(cipher, key, iv, data, Direction::Encrypt { tag: None })?;
    Ok(r.ok_or(Errno::ENOTRECOVERABLE)?.to_vec())
}

/// The counterpart. `EBADMSG` if there is padding, and it is wrong.
pub fn openssl_decrypt(cipher: &str, key: &[u8], iv: &[u8], data: &[u8]) -> Result<Erased> {
    openssl_crypt(cipher, key, iv, data, Direction::Decrypt { tag: None })?.ok_or(Errno::EBADMSG)
}

/// Encrypts with authentication, for example with aes-256-gcm, and fills in the tag.
pub fn openssl_aead_encrypt(
    cipher: &str,
    key: &[u8],
    iv: &[u8],
    data: &[u8],
    tag: &mut [u8],
) -> Result<Vec<u8>> {
    let direction = Direction::Encrypt { tag: Some(tag) };
    let r = openssl_crypt(cipher, key, iv, data, direction)?;
    Ok(r.ok_or(Errno::ENOTRECOVERABLE)?.to_vec())
}

/// The counterpart. `None` if key, data or tag are wrong.
pub fn openssl_aead_decrypt(
    cipher: &str,
    key: &[u8],
    iv: &[u8],
    data: &[u8],
    tag: &[u8],
) -> Result<Option<Erased>> {
    openssl_crypt(cipher, key, iv, data, Direction::Decrypt { tag: Some(tag) })
}

/// `PKCS5_PBKDF2_HMAC()`
pub fn openssl_pbkdf2_hmac(
    digest_alg: &str,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    size: usize,
) -> Result<Erased> {
    let lib = libcrypto(LOG_DEBUG)?;
    let md = fetch_digest(lib, digest_alg)?;
    let iterations = c_int::try_from(iterations).map_err(|_e| Errno::EINVAL)?;
    let mut derived = Erased::from(vec![0; size]);
    // SAFETY: the digest is valid, and all buffers come with their sizes.
    let r = unsafe {
        (lib.PKCS5_PBKDF2_HMAC)(
            password.as_ptr().cast(),
            int_len(password)?,
            salt.as_ptr(),
            int_len(salt)?,
            iterations,
            md.p,
            int_len(&derived)?,
            derived.as_mut_ptr(),
        )
    };
    lib.check(r == 1, "PBKDF2 failed")?;
    Ok(derived)
}

pub fn openssl_cipher(
    alg: &str,
    bits: usize,
    mode: &str,
    key: &[u8],
    iv: &[u8],
    data: &[u8],
) -> Result<Vec<u8>> {
    openssl_cipher_many(alg, bits, mode, key, iv, &[data])
}

fn kdf_new(lib: &'static LibCrypto, algorithm: &CStr, what: &str) -> Result<Owned<EVP_KDF_CTX>> {
    // SAFETY: the name is a string, and NULL stands for the default context and no properties.
    let kdf = unsafe { (lib.EVP_KDF_fetch)(null_mut(), algorithm.as_ptr(), null()) };
    let kdf = lib.own(kdf, what)?;
    // SAFETY: the algorithm is valid, and the context takes a reference of its own.
    let ctx = unsafe { (lib.EVP_KDF_CTX_new)(kdf.p) };
    lib.own(ctx, "Failed to create new EVP_KDF_CTX")
}

fn kdf_derive(
    ctx: &Owned<EVP_KDF_CTX>,
    params: &Owned<OSSL_PARAM>,
    size: usize,
    what: &str,
) -> Result<Erased> {
    let mut buf = Erased::from(vec![0; size]);
    // SAFETY: the context and the parameters are valid, and the size is that of the buffer.
    let r = unsafe { (ctx.lib.EVP_KDF_derive)(ctx.p, buf.as_mut_ptr(), size, params.p) };
    ctx.lib.check(r > 0, what)?;
    Ok(buf)
}

/// Single-step ("concat") KDF with a digest as its auxiliary function, see EVP_KDF-SS(7).
///
/// # Panics
/// If `size` is 0.
#[expect(clippy::panic_in_result_fn, reason = "an assertion in C, too")]
pub fn kdf_ss_derive(
    digest: &str,
    key: &[u8],
    salt: Option<&[u8]>,
    info: Option<&[u8]>,
    size: usize,
) -> Result<Erased> {
    assert!(size > 0, "there is something to derive");
    let digest = cstring(digest)?;
    let lib = libcrypto(LOG_DEBUG)?;
    let ctx = kdf_new(lib, c"SSKDF", "Failed to create new EVP_KDF")?;
    let mut params = Params::new(lib)?;
    params.utf8(
        c"digest",
        &digest,
        "Failed to add KDF-SS OSSL_KDF_PARAM_DIGEST",
    )?;
    params.octets(c"key", key, "Failed to add KDF-SS OSSL_KDF_PARAM_KEY")?;
    if let Some(salt) = salt {
        params.octets(c"salt", salt, "Failed to add KDF-SS OSSL_KDF_PARAM_SALT")?;
    }
    if let Some(info) = info {
        params.octets(c"info", info, "Failed to add KDF-SS OSSL_KDF_PARAM_INFO")?;
    }
    let params = params.build("Failed to build KDF-SS OSSL_PARAM")?;
    kdf_derive(&ctx, &params, size, "OpenSSL KDF-SS derive failed")
}

/// Key-based KDF with HMAC, see EVP_KDF-KB(7). `mode` is "COUNTER" or "FEEDBACK", and key, salt, info and
/// seed are what SP800-108 calls KI, Label, Context and IV.
///
/// # Panics
/// If the mode is another one, or `size` is 0.
#[expect(clippy::panic_in_result_fn, reason = "assertions in C, too")]
pub fn kdf_kb_hmac_derive(
    mode: &str,
    digest: &str,
    key: Option<&[u8]>,
    salt: Option<&[u8]>,
    info: Option<&[u8]>,
    seed: Option<&[u8]>,
    size: usize,
) -> Result<Erased> {
    assert!(
        ["COUNTER", "FEEDBACK"]
            .iter()
            .any(|m| m.eq_ignore_ascii_case(mode)),
        "the mode is one of the two that there are"
    );
    assert!(size > 0, "there is something to derive");
    let (mode, digest) = (cstring(mode)?, cstring(digest)?);
    let lib = libcrypto(LOG_DEBUG)?;
    let ctx = kdf_new(lib, c"KBKDF", "Failed to create new EVP_KDF")?;
    let mut params = Params::new(lib)?;
    params.utf8(c"mac", c"HMAC", "Failed to add KDF-KB OSSL_KDF_PARAM_MAC")?;
    params.utf8(c"mode", &mode, "Failed to add KDF-KB OSSL_KDF_PARAM_MODE")?;
    params.utf8(
        c"digest",
        &digest,
        "Failed to add KDF-KB OSSL_KDF_PARAM_DIGEST",
    )?;
    for (name, value, what) in [
        (c"key", key, "Failed to add KDF-KB OSSL_KDF_PARAM_KEY"),
        (c"salt", salt, "Failed to add KDF-KB OSSL_KDF_PARAM_SALT"),
        (c"info", info, "Failed to add KDF-KB OSSL_KDF_PARAM_INFO"),
        (c"seed", seed, "Failed to add KDF-KB OSSL_KDF_PARAM_SEED"),
    ] {
        if let Some(value) = value {
            params.octets(name, value, what)?;
        }
    }
    let params = params.build("Failed to build KDF-KB OSSL_PARAM")?;
    kdf_derive(&ctx, &params, size, "OpenSSL KDF-KB derive failed")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Argon2IdParameters {
    pub memcost_bytes: u64,
    pub iterations: u32,
    pub lanes: u32,
}

/// Unlike [`Argon2IdParameters::default()`], which is all zeros, something to derive a key with
pub const ARGON2ID_PARAMETERS_DEFAULT: Argon2IdParameters = Argon2IdParameters {
    memcost_bytes: 64 * 1024 * 1024,
    iterations: 8,
    lanes: 4,
};

/// Sets the size of the library's thread pool, and restores it when dropped.
struct MaxThreads(&'static LibCrypto, u64);

impl MaxThreads {
    fn set(lib: &'static LibCrypto, n: u32) -> Result<Option<Self>> {
        let Some(set) = lib.OSSL_set_max_threads.filter(|_| n > 1) else {
            return Ok(None);
        };
        // SAFETY: NULL is the default context.
        let saved = lib
            .OSSL_get_max_threads
            .map_or(0, |get| unsafe { get(null_mut()) });
        // SAFETY: as above.
        let r = unsafe { set(null_mut(), n.into()) };
        lib.check(r != 0, "Failed to set Argon2id thread pool size")?;
        Ok(Some(Self(lib, saved)))
    }
}

impl Drop for MaxThreads {
    fn drop(&mut self) {
        if let Some(set) = self.0.OSSL_set_max_threads {
            // SAFETY: NULL is the default context.
            unsafe { set(null_mut(), self.1) };
        }
    }
}

/// Argon2id, see EVP_KDF-ARGON2(7). An empty password or salt is as good as none, which the library refuses.
///
/// # Panics
/// If `size` or one of the parameters is 0.
#[expect(clippy::panic_in_result_fn, reason = "assertions in C, too")]
pub fn kdf_argon2id_derive(
    pass: &[u8],
    salt: &[u8],
    params: &Argon2IdParameters,
    size: usize,
) -> Result<Erased> {
    assert!(size > 0, "there is something to derive");
    assert!(
        params.memcost_bytes > 0 && params.iterations > 0 && params.lanes > 0,
        "all parameters are set"
    );
    let lib = libcrypto(LOG_DEBUG)?;
    let ctx = kdf_new(
        lib,
        c"ARGON2ID",
        "Failed to create new EVP_KDF for ARGON2ID",
    )?;
    let mut p = Params::new(lib)?;
    if !pass.is_empty() {
        p.octets(c"pass", pass, "Failed to add ARGON2ID pass")?;
    }
    if !salt.is_empty() {
        p.octets(c"salt", salt, "Failed to add ARGON2ID salt")?;
    }
    let Ok(memcost_kb) = u32::try_from(params.memcost_bytes / 1024) else {
        log_debug!(
            "Argon2id memory cost too large: {} bytes",
            params.memcost_bytes
        );
        return Err(Errno::EINVAL);
    };
    p.uint(c"memcost", memcost_kb, "Failed to add ARGON2ID memcost")?;
    p.uint(c"iter", params.iterations, "Failed to add ARGON2ID iter")?;
    p.uint(c"lanes", params.lanes, "Failed to add ARGON2ID lanes")?;
    if params.lanes > 1 && lib.OSSL_set_max_threads.is_some() {
        p.uint(c"threads", params.lanes, "Failed to add ARGON2ID threads")?;
    }
    let p = p.build("Failed to build ARGON2ID OSSL_PARAM")?;
    let _max_threads = MaxThreads::set(lib, params.lanes)?;
    kdf_derive(&ctx, &p, size, "OpenSSL ARGON2ID derive failed")
}

/// HKDF (RFC 5869) with the key as input keying material, which must not be empty, while salt and info may
/// be. The size is at most 255 times that of the digest.
///
/// # Panics
/// If `key` is empty, or `size` is 0.
#[expect(clippy::panic_in_result_fn, reason = "assertions in C, too")]
pub fn kdf_hkdf_derive(
    digest: &str,
    key: &[u8],
    salt: &[u8],
    info: &[u8],
    size: usize,
) -> Result<Erased> {
    assert!(!key.is_empty(), "there is something to derive from");
    assert!(size > 0, "there is something to derive");
    let digest = cstring(digest)?;
    let lib = libcrypto(LOG_DEBUG)?;
    let ctx = kdf_new(lib, c"HKDF", "Failed to create new EVP_KDF")?;
    let mut params = Params::new(lib)?;
    params.utf8(
        c"digest",
        &digest,
        "Failed to add HKDF OSSL_KDF_PARAM_DIGEST",
    )?;
    params.octets(c"key", key, "Failed to add HKDF OSSL_KDF_PARAM_KEY")?;
    if !salt.is_empty() {
        params.octets(c"salt", salt, "Failed to add HKDF OSSL_KDF_PARAM_SALT")?;
    }
    if !info.is_empty() {
        params.octets(c"info", info, "Failed to add HKDF OSSL_KDF_PARAM_INFO")?;
    }
    let params = params.build("Failed to build HKDF OSSL_PARAM")?;
    kdf_derive(&ctx, &params, size, "OpenSSL HKDF derive failed")
}

pub fn kdf_hkdf_sha256(key: &[u8], salt: &[u8], info: &[u8], size: usize) -> Result<Erased> {
    kdf_hkdf_derive("SHA256", key, salt, info, size)
}

fn pkey_ctx_new(pkey: &Pkey) -> Result<Owned<EVP_PKEY_CTX>> {
    let lib = pkey.0.lib;
    // SAFETY: the key is valid, the context takes a reference of its own, and NULL stands for no engine.
    let ctx = unsafe { (lib.EVP_PKEY_CTX_new)(pkey.0.p, null_mut()) };
    lib.own(ctx, "Failed to create new EVP_PKEY_CTX")
}

/// Calls the `EVP_PKEY_*_init()` function of an operation.
fn pkey_ctx_init(
    ctx: &Owned<EVP_PKEY_CTX>,
    init: unsafe extern "C" fn(*mut EVP_PKEY_CTX) -> c_int,
) -> Result {
    // SAFETY: a valid context is all that the functions of this type want.
    let r = unsafe { init(ctx.p) };
    ctx.lib.check(r > 0, "Failed to initialize EVP_PKEY_CTX")
}

fn set_rsa_oaep_label(ctx: &Owned<EVP_PKEY_CTX>, label: &CStr) -> Result {
    let size = int_len(label.to_bytes_with_nul())?;
    // SAFETY: the label is a string.
    let copy = unsafe { libc::strdup(label.as_ptr()) };
    if copy.is_null() {
        return Err(Errno::ENOMEM);
    }
    // SAFETY: the copy has this size, and may be kept, since nobody else has it.
    let r = unsafe { (ctx.lib.EVP_PKEY_CTX_set0_rsa_oaep_label)(ctx.p, copy.cast(), size) };
    if r <= 0 {
        // SAFETY: the context takes the copy only if it succeeds.
        unsafe { libc::free(copy.cast()) };
    }
    ctx.lib.check(r > 0, "Failed to configure RSA-OAEP label")
}

/// Encrypts with RSA-OAEP and this digest algorithm, for the mask as well, `EOPNOTSUPP` if it is not known.
///
/// The NUL at the end of the C string is part of the label, as the TPM 2.0 specification wants it: pass
/// "DUPLICATE", and the label is these letters and a NUL. No label and an empty one, which is a NUL, are
/// different things.
///
/// # Panics
/// If there is nothing to encrypt.
#[expect(clippy::panic_in_result_fn, reason = "an assertion in C, too")]
pub fn rsa_oaep_encrypt_bytes(
    pkey: &Pkey,
    digest_alg: &str,
    label: Option<&str>,
    decrypted: &[u8],
) -> Result<Vec<u8>> {
    assert!(!decrypted.is_empty(), "there is something to encrypt");
    let lib = pkey.0.lib;
    let md = fetch_digest(lib, digest_alg)?;
    let label = label.map(cstring).transpose()?;
    let ctx = pkey_ctx_new(pkey)?;
    pkey_ctx_init(&ctx, lib.EVP_PKEY_encrypt_init)?;
    // SAFETY: the context is valid, and the library checks whether its key can have a padding.
    let r = unsafe { (lib.EVP_PKEY_CTX_set_rsa_padding)(ctx.p, RSA_PKCS1_OAEP_PADDING) };
    lib.check(r > 0, "Failed to configure RSA-OAEP padding")?;
    // SAFETY: the context is valid, and the digest outlives it.
    let r = unsafe { (lib.EVP_PKEY_CTX_set_rsa_oaep_md)(ctx.p, md.p) };
    lib.check(r > 0, "Failed to configure RSA-OAEP MD")?;
    if let Some(label) = label {
        set_rsa_oaep_label(&ctx, &label)?;
    }

    let (data, data_size) = (decrypted.as_ptr(), decrypted.len());
    let mut size = 0;
    // SAFETY: the size is that of the data, and without a buffer nothing is written but its size.
    let r = unsafe { (lib.EVP_PKEY_encrypt)(ctx.p, null_mut(), &raw mut size, data, data_size) };
    lib.check(r > 0, "Failed to determine RSA-OAEP encrypted key size")?;
    let mut buf = vec![0; size];
    let out = buf.as_mut_ptr();
    // SAFETY: the sizes are those of the data and of the buffer.
    let r = unsafe { (lib.EVP_PKEY_encrypt)(ctx.p, out, &raw mut size, data, data_size) };
    lib.check(r > 0, "Failed to RSA-OAEP encrypt")?;
    buf.truncate(size);
    Ok(buf)
}

/// The size of a disk encryption key to encrypt with this RSA key, as PKCS#11 tokens do. `EBADMSG` if it is
/// not an RSA key.
pub fn rsa_pkey_to_suitable_key_size(pkey: &Pkey) -> Result<usize> {
    if pkey.base_id() != EVP_PKEY_RSA {
        log_debug!("X.509 certificate does not refer to RSA key.");
        return Err(Errno::EBADMSG);
    }
    // SAFETY: the key is valid.
    let bits = unsafe { (pkey.0.lib.EVP_PKEY_get_bits)(pkey.0.p) };
    log_debug!("Bits in RSA key: {bits}");
    // OAEP needs twice the size of the digest and 2 bytes. Half the size of the modulus leaves room for it.
    usize::try_from(bits / 8 / 2)
        .ok()
        .filter(|size| *size > 0)
        .ok_or_else(|| {
            log_debug!("Uh, RSA key size too short?");
            Errno::EIO
        })
}

fn bin2bn(lib: &'static LibCrypto, bytes: &[u8], what: &str) -> Result<Owned<BIGNUM>> {
    let size = int_len(bytes)?;
    // SAFETY: the size is that of the slice.
    lib.own(
        unsafe { (lib.BN_bin2bn)(bytes.as_ptr(), size, null_mut()) },
        what,
    )
}

fn bn_param(pkey: &Pkey, name: &CStr, what: &str) -> Result<Owned<BIGNUM>> {
    let lib = pkey.0.lib;
    let mut bn = null_mut();
    // SAFETY: the key and the name are valid.
    let r = unsafe { (lib.EVP_PKEY_get_bn_param)(pkey.0.p, name.as_ptr(), &raw mut bn) };
    lib.check(r != 0, what)?;
    lib.own(bn, what)
}

fn pkey_public_from_params(
    ctx: &Owned<EVP_PKEY_CTX>,
    params: &Owned<OSSL_PARAM>,
    what: &str,
) -> Result<Pkey> {
    let mut pkey = null_mut();
    // SAFETY: the context and the parameters are valid.
    let r =
        unsafe { (ctx.lib.EVP_PKEY_fromdata)(ctx.p, &raw mut pkey, EVP_PKEY_PUBLIC_KEY, params.p) };
    ctx.lib.check(r > 0, what)?;
    ctx.lib.own(pkey, what).map(Pkey::new)
}

/// A public RSA key. Both numbers are big-endian.
///
/// # Panics
/// If one of them is empty.
#[expect(clippy::panic_in_result_fn, reason = "an assertion in C, too")]
pub fn rsa_pkey_from_n_e(n: &[u8], e: &[u8]) -> Result<Pkey> {
    assert!(!n.is_empty() && !e.is_empty(), "both numbers are there");
    let lib = libcrypto(LOG_DEBUG)?;
    // SAFETY: the name is a string, and NULL stands for the default context and no properties.
    let ctx = unsafe { (lib.EVP_PKEY_CTX_new_from_name)(null_mut(), c"RSA".as_ptr(), null()) };
    let ctx = lib.own(ctx, "Failed to create new EVP_PKEY_CTX")?;
    pkey_ctx_init(&ctx, lib.EVP_PKEY_fromdata_init)?;
    let bn_n = bin2bn(lib, n, "Failed to create BIGNUM n")?;
    let bn_e = bin2bn(lib, e, "Failed to create BIGNUM e")?;
    let mut params = Params::new(lib)?;
    params.bn(c"n", &bn_n, "Failed to push n to RSA params")?;
    params.bn(c"e", &bn_e, "Failed to push e to RSA params")?;
    let params = params.build("Failed to build RSA OSSL_PARAM")?;
    pkey_public_from_params(&ctx, &params, "Failed to create RSA EVP_PKEY")
}

/// Big-endian, without leading zeros
fn bn_to_bytes(bn: &Owned<BIGNUM>) -> Vec<u8> {
    // SAFETY: the number is valid.
    let bits = unsafe { (bn.lib.BN_num_bits)(bn.p) };
    let mut bytes = vec![0; (bits as usize).div_ceil(8)];
    // SAFETY: the library writes as many bytes as it takes for these bits.
    let size = unsafe { (bn.lib.BN_bn2bin)(bn.p, bytes.as_mut_ptr()) };
    assert_eq!(size as usize, bytes.len(), "the number has these bits");
    bytes
}

/// "n" and "e" of an RSA key, big-endian and without leading zeros.
pub fn rsa_pkey_to_n_e(pkey: &Pkey) -> Result<(Vec<u8>, Vec<u8>)> {
    let bn_n = bn_param(pkey, c"n", "Failed to get RSA n")?;
    let bn_e = bn_param(pkey, c"e", "Failed to get RSA e")?;
    Ok((bn_to_bytes(&bn_n), bn_to_bytes(&bn_e)))
}

fn ec_group(lib: &'static LibCrypto, curve_id: i32) -> Result<Owned<EC_GROUP>> {
    // SAFETY: any number will do.
    let group = unsafe { (lib.EC_GROUP_new_by_curve_name)(curve_id) };
    lib.own(group, format_args!("ECC curve id {curve_id} not supported"))
}

fn ec_pkey_ctx(lib: &'static LibCrypto) -> Result<Owned<EVP_PKEY_CTX>> {
    // SAFETY: the function takes any type.
    let ctx = unsafe { (lib.EVP_PKEY_CTX_new_id)(EVP_PKEY_EC, null_mut()) };
    lib.own(ctx, "Failed to create new EVP_PKEY_CTX")
}

fn ec_point_new(group: &Owned<EC_GROUP>, what: &str) -> Result<Owned<EC_POINT>> {
    let lib = group.lib;
    // SAFETY: the group is valid, and the point does not refer to it.
    let point = unsafe { (lib.EC_POINT_new)(group.p) };
    lib.own(point, what)
}

fn ec_point_to_bytes(
    group: &Owned<EC_GROUP>,
    point: &Owned<EC_POINT>,
    form: c_uint,
    log_level: i32,
    what: &str,
) -> Result<Vec<u8>> {
    let lib = group.lib;
    let mut buf = null_mut();
    // SAFETY: the group and the point are valid, and the library allocates the buffer.
    let size =
        unsafe { (lib.EC_POINT_point2buf)(group.p, point.p, form, &raw mut buf, null_mut()) };
    if size == 0 {
        return Err(log_openssl_errors(lib, log_level, format_args!("{what}")));
    }
    // SAFETY: the buffer has the size that the library returned, and is ours.
    Ok(unsafe { lib.take_buffer(buf, size) })
}

/// The NID of the curve whose name is in the buffer, up to the first NUL
fn curve_name_to_nid(lib: &LibCrypto, name: &[u8]) -> c_int {
    CStr::from_bytes_until_nul(name).map_or(NID_UNDEF, |name| {
        // SAFETY: the name is a string.
        unsafe { (lib.OBJ_sn2nid)(name.as_ptr()) }
    })
}

/// A public key on the curve with this NID. Both coordinates are big-endian.
pub fn ecc_pkey_from_curve_x_y(curve_id: i32, x: &[u8], y: &[u8]) -> Result<Pkey> {
    let lib = libcrypto(LOG_DEBUG)?;
    let ctx = ec_pkey_ctx(lib)?;
    let bn_x = bin2bn(lib, x, "Failed to create BIGNUM x")?;
    let bn_y = bin2bn(lib, y, "Failed to create BIGNUM y")?;
    let group = ec_group(lib, curve_id)?;
    let point = ec_point_new(&group, "Failed to create new EC_POINT")?;
    // SAFETY: all objects are valid, and NULL has the library make the BN_CTX that it needs.
    let r = unsafe {
        (lib.EC_POINT_set_affine_coordinates)(group.p, point.p, bn_x.p, bn_y.p, null_mut())
    };
    lib.check(r != 0, "Failed to set ECC coordinates")?;
    pkey_ctx_init(&ctx, lib.EVP_PKEY_fromdata_init)?;
    // SAFETY: the function takes any number.
    let name = unsafe { (lib.OSSL_EC_curve_nid2name)(curve_id) };
    lib.check(
        !name.is_null(),
        "Failed to add ECC OSSL_PKEY_PARAM_GROUP_NAME",
    )?;
    // SAFETY: the names of curves are constant strings of the library, which is never unloaded.
    let name = unsafe { CStr::from_ptr(name) };
    let public = ec_point_to_bytes(
        &group,
        &point,
        POINT_CONVERSION_UNCOMPRESSED,
        LOG_DEBUG,
        "Failed to convert ECC point to buffer",
    )?;
    let mut params = Params::new(lib)?;
    params.utf8(
        c"group",
        name,
        "Failed to add ECC OSSL_PKEY_PARAM_GROUP_NAME",
    )?;
    params.octets(c"pub", &public, "Failed to add ECC OSSL_PKEY_PARAM_PUB_KEY")?;
    let params = params.build("Failed to build ECC OSSL_PARAM")?;
    pkey_public_from_params(&ctx, &params, "Failed to create ECC EVP_PKEY")
}

/// The NID of the curve, and the coordinates, big-endian and as wide as the field of the curve: TPMs refuse
/// a key without its leading zeros, and the name of an object is a hash of them.
pub fn ecc_pkey_to_curve_x_y(pkey: &Pkey) -> Result<(i32, Vec<u8>, Vec<u8>)> {
    let lib = pkey.0.lib;
    let (get, param) = (lib.EVP_PKEY_get_utf8_string_param, c"group".as_ptr());
    let mut size = 0;
    // SAFETY: the key and the name are valid, and without a buffer nothing is written but its size.
    let r = unsafe { get(pkey.0.p, param, null_mut(), 0, &raw mut size) };
    lib.check(r != 0, "Failed to get ECC group name size")?;
    let mut name = vec![0u8; size + 1];
    let (buf, len) = (name.as_mut_ptr().cast(), name.len());
    // SAFETY: the key and the name are valid, and the size is that of the buffer.
    let r = unsafe { get(pkey.0.p, param, buf, len, null_mut()) };
    lib.check(r != 0, "Failed to get ECC group name")?;
    let curve_id = curve_name_to_nid(lib, &name);
    lib.check(curve_id != NID_UNDEF, "Failed to get ECC curve id")?;
    let bn_x = bn_param(pkey, c"qx", "Failed to get ECC point x")?;
    let bn_y = bn_param(pkey, c"qy", "Failed to get ECC point y")?;
    let group = ec_group(lib, curve_id)?;
    // SAFETY: the group is valid.
    let bits = unsafe { (lib.EC_GROUP_get_degree)(group.p) };
    let size = (bits as usize).div_ceil(8);
    let marshal = |bn: &Owned<BIGNUM>, name: char| {
        let mut bytes = vec![0; size];
        // SAFETY: the size is that of the buffer.
        if unsafe { (lib.BN_bn2binpad)(bn.p, bytes.as_mut_ptr(), int_len(&bytes)?) } < 0 {
            log_debug!("Failed to marshal ECC point {name} to {size} bytes.");
            return Err(Errno::EIO);
        }
        Ok(bytes)
    };
    Ok((curve_id, marshal(&bn_x, 'x')?, marshal(&bn_y, 'y')?))
}

/// Generates a private key on the curve with this NID.
pub fn ecc_pkey_new(curve_id: i32) -> Result<Pkey> {
    let lib = libcrypto(LOG_DEBUG)?;
    let ctx = ec_pkey_ctx(lib)?;
    pkey_ctx_init(&ctx, lib.EVP_PKEY_keygen_init)?;
    // SAFETY: the context is valid, and the function takes any number.
    let r = unsafe { (lib.EVP_PKEY_CTX_set_ec_paramgen_curve_nid)(ctx.p, curve_id) };
    lib.check(r > 0, format_args!("Failed to set ECC curve {curve_id}"))?;
    let mut pkey = null_mut();
    // SAFETY: the context is valid, and NULL has the library make a new key.
    let r = unsafe { (lib.EVP_PKEY_keygen)(ctx.p, &raw mut pkey) };
    lib.check(r > 0, "Failed to generate ECC key")?;
    lib.own(pkey, "Failed to generate ECC key").map(Pkey::new)
}

/// The secret that two keys share: it is the same with the private key of either and the public one of the
/// other.
pub fn ecc_ecdh(private_pkey: &Pkey, peer_pkey: &Pkey) -> Result<Erased> {
    let lib = private_pkey.0.lib;
    let ctx = pkey_ctx_new(private_pkey)?;
    pkey_ctx_init(&ctx, lib.EVP_PKEY_derive_init)?;
    // SAFETY: the context and the key are valid, and the context takes a reference of its own.
    let r = unsafe { (lib.EVP_PKEY_derive_set_peer)(ctx.p, peer_pkey.0.p) };
    lib.check(r > 0, "Failed to set ECC derive peer")?;
    let mut size = 0;
    // SAFETY: the context is valid, and without a buffer nothing is written but its size.
    let r = unsafe { (lib.EVP_PKEY_derive)(ctx.p, null_mut(), &raw mut size) };
    lib.check(r > 0, "Failed to get ECC shared secret size")?;
    let mut secret = Erased::from(vec![0; size]);
    // SAFETY: the context is valid, and the size is that of the buffer.
    let r = unsafe { (lib.EVP_PKEY_derive)(ctx.p, secret.as_mut_ptr(), &raw mut size) };
    lib.check(r > 0, "Failed to derive ECC shared secret")?;
    if size < secret.len() {
        secret = Erased::from(secret[..size].to_vec());
    }
    Ok(secret)
}

/// A digest of the public key: of `RSAPublicKey` in DER, or of the uncompressed point on a curve.
pub fn pubkey_fingerprint(pkey: &Pkey, digest_alg: &str) -> Result<Vec<u8>> {
    let lib = pkey.0.lib;
    let der = to_der(
        &pkey.0,
        lib.i2d_PublicKey,
        LOG_DEBUG,
        "Unable to convert public key to DER format",
    )?;
    openssl_digest(digest_alg, &der)
}

/// Signs the digest of `data`, or `data` itself without an algorithm, which only some types of keys can,
/// such as Ed25519. `EADDRNOTAVAIL` if the policy of the system does not allow this digest algorithm.
pub fn digest_and_sign(
    digest_alg: Option<&str>,
    private_key: &Pkey,
    data: &[u8],
) -> Result<Vec<u8>> {
    digest_and_sign_full(digest_alg, private_key, data, RsaPadding::Pkcs1)
}

pub fn digest_and_sign_full(
    digest_alg: Option<&str>,
    private_key: &Pkey,
    data: &[u8],
    padding: RsaPadding,
) -> Result<Vec<u8>> {
    let lib = private_key.0.lib;
    let md = digest_alg.map(|alg| fetch_digest(lib, alg)).transpose()?;
    let ctx = md_ctx_new(lib)?;
    let (md, key) = (md.as_ref().map_or(null_mut(), |md| md.p), private_key.0.p);
    let mut pctx = null_mut();
    // SAFETY: the context and the key are valid. The digest is, too, or it is NULL, which stands for none.
    if unsafe { (lib.EVP_DigestSignInit)(ctx.p, &raw mut pctx, md, null_mut(), key) } != 1 {
        // SAFETY: the function takes no arguments.
        let last = unsafe { (lib.ERR_peek_last_error)() };
        let e = log_openssl_errors(
            lib,
            LOG_DEBUG,
            format_args!("Failed to initialize signature context"),
        );
        // Many distributions switch off signatures with SHA-1.
        return Err(if err_get_reason(last) == EVP_R_INVALID_DIGEST {
            Errno::EADDRNOTAVAIL
        } else {
            e
        });
    }
    // SAFETY: EVP_DigestSignInit() has filled it in, and it belongs to the other context.
    unsafe { padding.set(lib, pctx) }?;
    let (p, len) = (data.as_ptr(), data.len());
    let mut size = 0;
    // SAFETY: the size is that of the data, and without a buffer nothing is written but its size.
    let r = unsafe { (lib.EVP_DigestSign)(ctx.p, null_mut(), &raw mut size, p, len) };
    lib.check(r == 1, "Failed to determine size of signature")?;
    let mut sig = vec![0; size];
    // SAFETY: the sizes are those of the data and of the buffer.
    let r = unsafe { (lib.EVP_DigestSign)(ctx.p, sig.as_mut_ptr(), &raw mut size, p, len) };
    lib.check(r == 1, "Failed to sign data")?;
    sig.truncate(size);
    Ok(sig)
}

/// Whether `signature` is one of `data` by this key, as [`digest_and_sign()`] makes them.
pub fn digest_verify(
    digest_alg: Option<&str>,
    public_key: &Pkey,
    signature: &[u8],
    data: &[u8],
) -> Result<bool> {
    digest_verify_full(digest_alg, public_key, signature, data, RsaPadding::Pkcs1)
}

pub fn digest_verify_full(
    digest_alg: Option<&str>,
    public_key: &Pkey,
    signature: &[u8],
    data: &[u8],
    padding: RsaPadding,
) -> Result<bool> {
    let lib = public_key.0.lib;
    let md = digest_alg.map(|alg| fetch_digest(lib, alg)).transpose()?;
    let ctx = md_ctx_new(lib)?;
    let (md, key) = (md.as_ref().map_or(null_mut(), |md| md.p), public_key.0.p);
    let mut pctx = null_mut();
    // SAFETY: the context and the key are valid. The digest is, too, or it is NULL, which stands for none.
    let r = unsafe { (lib.EVP_DigestVerifyInit)(ctx.p, &raw mut pctx, md, null_mut(), key) };
    lib.check(r > 0, "Failed to initialize signature verification")?;
    // SAFETY: EVP_DigestVerifyInit() has filled it in, and it belongs to the other context.
    unsafe { padding.set(lib, pctx) }?;
    // SAFETY: the context is valid, and the sizes are those of the slices.
    let r = unsafe {
        (lib.EVP_DigestVerify)(
            ctx.p,
            signature.as_ptr(),
            signature.len(),
            data.as_ptr(),
            data.len(),
        )
    };
    if r <= 0 {
        lib.clear_errors();
    }
    Ok(r > 0)
}

pub fn string_hashsum(s: impl AsRef<[u8]>, md_algorithm: &str) -> Result<String> {
    openssl_digest(md_algorithm, s.as_ref()).map(hexmem)
}

pub fn string_hashsum_sha224(s: impl AsRef<[u8]>) -> Result<String> {
    string_hashsum(s, "SHA224")
}

pub fn string_hashsum_sha256(s: impl AsRef<[u8]>) -> Result<String> {
    string_hashsum(s, "SHA256")
}

fn ecc_pkey_generate_volume_keys(pkey: &Pkey) -> Result<(Erased, Vec<u8>)> {
    let lib = pkey.0.lib;
    let get = lib.EVP_PKEY_get_group_name;
    let mut size = 0;
    // SAFETY: the key is valid, and without a buffer nothing is written but its size.
    let r = unsafe { get(pkey.0.p, null_mut(), 0, &raw mut size) };
    lib.check(
        r == 1 && size > 0,
        "Failed to determine PKEY group name length",
    )?;
    let mut name = vec![0u8; size + 1];
    let (buf, len) = (name.as_mut_ptr().cast(), name.len());
    // SAFETY: the key is valid, and the size is that of the buffer.
    let r = unsafe { get(pkey.0.p, buf, len, &raw mut size) };
    lib.check(r == 1, "Failed to get PKEY group name")?;
    let pkey_new = ecc_pkey_new(curve_name_to_nid(lib, &name))
        .map_err(|e| log_debug_errno!(e, "Failed to generate a new EC keypair"))?;
    let decrypted_key = ecc_ecdh(&pkey_new, pkey)
        .map_err(|e| log_debug_errno!(e, "Failed to derive shared secret"))?;

    let mut buf = null_mut();
    // This is always the uncompressed point, see https://github.com/openssl/openssl/discussions/22835
    // SAFETY: the key is valid, and the library allocates the buffer.
    let size = unsafe { (lib.EVP_PKEY_get1_encoded_public_key)(pkey_new.0.p, &raw mut buf) };
    lib.check(
        size != 0,
        "Failed to convert the generated public key to SEC1 format",
    )?;
    // SAFETY: the buffer has the size that the library returned, and is ours.
    let saved_key = unsafe { lib.take_buffer(buf, size) };
    Ok((decrypted_key, saved_key))
}

fn rsa_pkey_generate_volume_keys(pkey: &Pkey, digest_alg: &str) -> Result<(Erased, Vec<u8>)> {
    let size = rsa_pkey_to_suitable_key_size(pkey).inspect_err(|r| {
        log_debug_errno_field!(r, "Failed to determine RSA public key size.");
    })?;
    log_debug!("Generating {size} bytes random key.");
    let mut decrypted_key = Erased::from(vec![0; size]);
    crypto_random_bytes(&mut decrypted_key)
        .map_err(|e| log_debug_errno!(e, "Failed to generate random key"))?;
    // No label is what CKZ_DATA_SPECIFIED with an empty source is for PKCS#11.
    let saved_key = rsa_oaep_encrypt_bytes(pkey, digest_alg, None, &decrypted_key)
        .map_err(|e| log_debug_errno!(e, "Failed to RSA-OAEP encrypt random key"))?;
    Ok((decrypted_key, saved_key))
}

/// A new key for a volume, and what to save so that the holder of the private key can get at it again: the
/// key encrypted with RSA-OAEP, or the public key of an ephemeral key pair, with which ECDH leads to it.
/// The digest algorithm for OAEP is SHA-1 if there is none.
pub fn pkey_generate_volume_keys(
    pkey: &Pkey,
    rsa_oaep_digest_alg: Option<&str>,
) -> Result<(Erased, Vec<u8>)> {
    match pkey.base_id() {
        EVP_PKEY_RSA => rsa_pkey_generate_volume_keys(pkey, rsa_oaep_digest_alg.unwrap_or("SHA-1")),
        EVP_PKEY_EC => ecc_pkey_generate_volume_keys(pkey),
        NID_UNDEF => {
            log_debug!("Failed to determine a type of public key.");
            Err(Errno::EINVAL)
        }
        other => {
            log_debug!(
                "Unsupported public key type: {}",
                nid_name(pkey.0.lib, other)
            );
            Err(Errno::EOPNOTSUPP)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeySourceType {
    File,
    Engine,
    Provider,
}

/// The argument of `--private-key-source=`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeySource {
    pub kind: KeySourceType,
    /// The name of the engine or provider
    pub source: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CertificateSourceType {
    File,
    Provider,
}

/// The argument of `--certificate-source=`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateSource {
    pub kind: CertificateSourceType,
    /// The name of the provider
    pub source: Option<String>,
}

impl Default for KeySource {
    fn default() -> Self {
        Self {
            kind: KeySourceType::File,
            source: None,
        }
    }
}

impl Default for CertificateSource {
    fn default() -> Self {
        Self {
            kind: CertificateSourceType::File,
            source: None,
        }
    }
}

pub fn parse_openssl_key_source_argument(argument: &str) -> Result<KeySource> {
    let (kind, source) = if argument == "file" {
        (KeySourceType::File, None)
    } else if let Some(e) = argument.strip_prefix("engine:") {
        (KeySourceType::Engine, Some(e))
    } else if let Some(e) = argument.strip_prefix("provider:") {
        (KeySourceType::Provider, Some(e))
    } else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid private key source '{argument}'"
        ));
    };
    Ok(KeySource {
        kind,
        source: source.map(str::to_owned),
    })
}

pub fn parse_openssl_certificate_source_argument(argument: &str) -> Result<CertificateSource> {
    let (kind, source) = if argument == "file" {
        (CertificateSourceType::File, None)
    } else if let Some(e) = argument.strip_prefix("provider:") {
        (CertificateSourceType::Provider, Some(e))
    } else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid certificate source '{argument}'"
        ));
    };
    Ok(CertificateSource {
        kind,
        source: source.map(str::to_owned),
    })
}

fn read_pem<T>(lib: &'static LibCrypto, data: &[u8], read: ReadPem<T>) -> Result<*mut T> {
    // SAFETY: the BIO is valid. Without a callback a passphrase is asked for on the terminal.
    with_mem_bio(lib, data, |bio| unsafe {
        read(bio, null_mut(), null(), null_mut())
    })
}

/// A BIO that reads from memory, and does not outlive it.
fn with_mem_bio<T>(
    lib: &'static LibCrypto,
    data: &[u8],
    f: impl FnOnce(*mut BIO) -> T,
) -> Result<T> {
    let len = int_len(data)?;
    // SAFETY: the BIO is freed before the data can go away.
    let p = unsafe { (lib.BIO_new_mem_buf)(data.as_ptr().cast(), len) };
    if p.is_null() {
        return Err(Errno::ENOMEM);
    }
    let bio = Owned { p, lib };
    Ok(f(bio.p))
}

/// `OpenSSLAskPasswordUI`: asks for passwords and PINs like the rest of systemd, wherever the library needs
/// one while this exists. Several of them have to go in the reverse order of their creation.
struct AskPasswordUi {
    functions: &'static UiFunctions,
    method: *mut UI_METHOD,
    previous_method: *const UI_METHOD,
    /// What the method has a pointer to
    _request: Box<Request>,
}

/// An [`AskPasswordRequest`] that owns what it refers to. The message comes from the library.
struct Request {
    keyring: Option<String>,
    icon: Option<String>,
    id: Option<String>,
    credential: Option<String>,
    flag_file: Option<String>,
    tty_fd: Option<OwnedFd>,
    hup_fd: Option<OwnedFd>,
    until: Usec,
}

impl Request {
    fn new(r: &AskPasswordRequest) -> Result<Self> {
        let string = |s: Option<&str>| s.map(str::to_owned);
        let fd = |fd: Option<BorrowedFd>| {
            fd.map(|fd| {
                fd.try_clone_to_owned()
                    .map_err(|e| sd_basic::errno::errno_of(&e))
            })
            .transpose()
        };
        Ok(Self {
            keyring: string(r.keyring),
            icon: string(r.icon),
            id: string(r.id),
            credential: string(r.credential),
            flag_file: string(r.flag_file),
            tty_fd: fd(r.tty_fd)?,
            hup_fd: fd(r.hup_fd)?,
            until: r.until,
        })
    }

    fn with_message<'a>(&'a self, message: Option<&'a str>) -> AskPasswordRequest<'a> {
        AskPasswordRequest {
            message,
            keyring: self.keyring.as_deref(),
            icon: self.icon.as_deref(),
            id: self.id.as_deref(),
            credential: self.credential.as_deref(),
            flag_file: self.flag_file.as_deref(),
            tty_fd: self.tty_fd.as_ref().map(AsFd::as_fd),
            hup_fd: self.hup_fd.as_ref().map(AsFd::as_fd),
            until: self.until,
        }
    }
}

impl AskPasswordUi {
    /// `None` if the library has no such interface.
    fn new(lib: &'static LibCrypto, request: &AskPasswordRequest) -> Result<Option<Self>> {
        let Some(functions) = &lib.ui else {
            log_debug!("OpenSSL UI API is not supported.");
            return Ok(None);
        };
        let request = Box::new(Request::new(request)?);
        // SAFETY: the name is a string, which the library copies.
        let method = unsafe { (functions.UI_create_method)(c"systemd-ask-password".as_ptr()) };
        lib.check(
            !method.is_null(),
            "Failed to initialize openssl user interface",
        )?;
        let reader: UiReader = openssl_ask_password_ui_read;
        // SAFETY: the method is valid, and the reader has the type that the library calls.
        if unsafe { (functions.UI_method_set_reader)(method, Some(reader)) } != 0 {
            let e = log_openssl_errors(
                lib,
                LOG_DEBUG,
                format_args!("Failed to set openssl user interface reader"),
            );
            // SAFETY: the method is ours, and not in use yet.
            unsafe { (functions.UI_destroy_method)(method) };
            return Err(e);
        }
        let data = (&raw const *request).cast_mut().cast();
        // SAFETY: the function takes no arguments.
        let previous_method = unsafe { (functions.UI_get_default_method)() };
        // SAFETY: the method is valid until it is destroyed on drop, which restores the previous one first.
        unsafe { (functions.UI_set_default_method)(method) };
        let ui = Self {
            functions,
            method,
            previous_method,
            _request: request,
        };
        // SAFETY: the method is valid, and the request lives as long as it.
        let r = unsafe { (functions.UI_method_set_ex_data)(method, 0, data) };
        lib.check(r != 0, "Failed to set extra data for UI method")?;
        Ok(Some(ui))
    }
}

impl Drop for AskPasswordUi {
    fn drop(&mut self) {
        let f = self.functions;
        // SAFETY: the function takes no arguments.
        let default_method = unsafe { (f.UI_get_default_method)() };
        assert!(
            std::ptr::eq(default_method, self.method),
            "the user interfaces go in the reverse order of their creation"
        );
        let previous = if self.previous_method.is_null() {
            // SAFETY: the function takes no arguments.
            unsafe { (f.UI_OpenSSL)() }
        } else {
            self.previous_method
        };
        // SAFETY: the method was the default before ours, so that whoever made it has not destroyed it yet.
        unsafe { (f.UI_set_default_method)(previous) };
        // SAFETY: the method is ours, and nothing refers to it once it is not the default anymore.
        unsafe { (f.UI_destroy_method)(self.method) };
    }
}

/// The library calls this for each string it wants or shows. 1 is success and 0 failure.
unsafe extern "C" fn openssl_ask_password_ui_read(ui: *mut UI, uis: *mut UI_STRING) -> c_int {
    let Ok(lib) = libcrypto(LOG_DEBUG) else {
        return 0;
    };
    let Some(f) = &lib.ui else { return 0 };
    // SAFETY: the library passes a valid string.
    let kind = unsafe { (f.UI_get_string_type)(uis) };
    let request = if kind == UIT_PROMPT {
        // SAFETY: the library passes a valid UI.
        let method = unsafe { (f.UI_get_method)(ui) };
        // SAFETY: the method is the one that this function was called for.
        let data = unsafe { (f.UI_method_get_ex_data)(method, 0) };
        // SAFETY: only our methods have this reader, and their extra data is NULL or a request that lives as long.
        unsafe { data.cast::<Request>().as_ref() }
    } else {
        None
    };
    let Some(request) = request else {
        // SAFETY: the function takes no arguments.
        let method = unsafe { (f.UI_OpenSSL)() };
        // SAFETY: the method is a constant of the library.
        let read = unsafe { (f.UI_method_get_reader)(method) };
        // SAFETY: the arguments are those that the library passed to a reader.
        return read.map_or(0, |read| unsafe { read(ui, uis) });
    };
    // SAFETY: the library passes a valid string.
    let message = unsafe { (f.UI_get0_output_string)(uis) };
    let message = (!message.is_null()).then(|| {
        // SAFETY: the text belongs to `uis`, which is there until this function returns.
        unsafe { CStr::from_ptr(message) }.to_string_lossy()
    });
    let flags = AskPasswordFlags::ACCEPT_CACHED | AskPasswordFlags::PUSH_CACHE;
    let l = match ask_password_auto(&request.with_message(message.as_deref()), flags) {
        Ok(l) => l,
        Err(e) => {
            log_error_errno!(e, "Failed to query for PIN");
            return 0;
        }
    };
    let [password] = &l[..] else {
        log_full!(LOG_ERR, "Expected only a single password/pin.");
        return 0;
    };
    let password = Erased::from([password.as_bytes(), b"\0"].concat());
    // SAFETY: the objects are those that the library passed, and it copies the password, which ends with a NUL.
    if unsafe { (f.UI_set_result)(ui, uis, password.as_ptr().cast()) } != 0 {
        log_openssl_errors(
            lib,
            LOG_DEBUG,
            format_args!("Failed to set user interface result"),
        );
        return 0;
    }
    1
}

/// What a provider finds at a URI. `kind` is the type to look for, `kinds` and `what` are its names.
fn load_from_provider<T: Object>(
    lib: &'static LibCrypto,
    provider: &str,
    uri: &str,
    ui: Option<&AskPasswordUi>,
    (kind, kinds, what): (c_int, &str, &str),
    get: GetFromStore<T>,
) -> Result<Owned<T>> {
    let c_uri = cstring(uri)?;
    // The provider works without configuration in /etc/ this way. OpenSSL recommends to load 'default' too.
    for name in [provider, "default"] {
        let c_name = cstring(name)?;
        // SAFETY: the name is a string, and NULL stands for the default context.
        let p = unsafe { (lib.OSSL_PROVIDER_try_load)(null_mut(), c_name.as_ptr(), 1) };
        lib.check(
            !p.is_null(),
            format_args!("Failed to load OpenSSL provider '{name}'"),
        )?;
    }
    let method = ui.map_or(null_mut(), |ui| ui.method);
    // SAFETY: the URI is a string, and the method NULL, which stands for the default one, or valid as long as `ui`.
    let store =
        unsafe { (lib.OSSL_STORE_open)(c_uri.as_ptr(), method, null_mut(), null(), null_mut()) };
    let store = lib.own(
        store,
        format_args!("Failed to open OpenSSL store via '{uri}'"),
    )?;
    // SAFETY: the store is valid, and nothing was loaded from it yet.
    let r = unsafe { (lib.OSSL_STORE_expect)(store.p, kind) };
    lib.check(r != 0, format_args!("Failed to filter store by {kinds}"))?;
    // SAFETY: the store is valid.
    let info = unsafe { (lib.OSSL_STORE_load)(store.p) };
    let info = lib.own(
        info,
        format_args!("Failed to load OpenSSL store via '{uri}'"),
    )?;
    // SAFETY: the information is valid, and what the function returns has a reference of its own.
    let object = unsafe { get(info.p) };
    lib.own(object, format_args!("Failed to load {what} via '{uri}'"))
}

fn load_key_from_engine(
    lib: &'static LibCrypto,
    engine: &str,
    uri: &str,
    ui: Option<&AskPasswordUi>,
) -> Result<Owned<EVP_PKEY>> {
    let Some(f) = &lib.engine else {
        log_debug!("ENGINE API is not available in the loaded OpenSSL library.");
        return Err(Errno::EOPNOTSUPP);
    };
    let (c_engine, c_uri) = (cstring(engine)?, cstring(uri)?);
    // SAFETY: the name is a string.
    let e = unsafe { (f.ENGINE_by_id)(c_engine.as_ptr()) };
    lib.check(
        !e.is_null(),
        format_args!("Failed to load signing engine '{engine}'"),
    )?;
    // SAFETY: the engine is valid until it is freed below.
    let r = if unsafe { (f.ENGINE_init)(e) } == 0 {
        let what = format_args!("Failed to initialize signing engine '{engine}'");
        Err(log_openssl_errors(lib, LOG_DEBUG, what))
    } else {
        let method = ui.map_or(null_mut(), |ui| ui.method);
        // SAFETY: the engine is initialized, the URI is a string, and the method NULL or valid as long as `ui`.
        let key = unsafe { (f.ENGINE_load_private_key)(e, c_uri.as_ptr(), method, null_mut()) };
        lib.own(key, format_args!("Failed to load private key from '{uri}'"))
    };
    // SAFETY: the reference is ours, and a key that uses the engine has its own.
    unsafe { (f.ENGINE_free)(e) };
    r
}

fn load_x509_certificate_from_file(lib: &'static LibCrypto, path: &str) -> Result<Owned<X509_st>> {
    let flags = ReadFullFileFlags::CONNECT_SOCKET;
    let rawcert = read_full_file_full(AT_FDCWD, path, None, None, flags, None)
        .map_err(|e| log_debug_errno!(e, "Failed to read certificate file '{path}'"))?;
    let p = read_pem(lib, &rawcert, lib.PEM_read_bio_X509)?;
    lib.own(p, "Failed to parse X.509 certificate")
        .map_err(|_e| Errno::EBADMSG)
}

/// Reads a certificate from a PEM file, or from where the provider finds it.
pub fn openssl_load_x509_certificate(
    source: &CertificateSource,
    certificate: &str,
) -> Result<X509> {
    let lib = libcrypto(LOG_DEBUG)?;
    let r = match (source.kind, &source.source) {
        (CertificateSourceType::File, _) => load_x509_certificate_from_file(lib, certificate),
        (CertificateSourceType::Provider, Some(provider)) => {
            let what = (OSSL_STORE_INFO_CERT, "X.509 certificates", "certificate");
            load_from_provider(
                lib,
                provider,
                certificate,
                None,
                what,
                lib.OSSL_STORE_INFO_get1_CERT,
            )
        }
        (CertificateSourceType::Provider, None) => Err(Errno::EINVAL),
    };
    r.map(X509).map_err(|e| {
        let source = source.source.as_deref().unwrap_or("(null)");
        log_debug_errno!(
            e,
            "Failed to load certificate '{certificate}' from OpenSSL certificate source {source}"
        )
    })
}

fn openssl_load_private_key_from_file(
    lib: &'static LibCrypto,
    path: &str,
) -> Result<Owned<EVP_PKEY>> {
    let flags = ReadFullFileFlags::SECURE
        | ReadFullFileFlags::WARN_WORLD_READABLE
        | ReadFullFileFlags::CONNECT_SOCKET;
    let rawkey = read_full_file_full(AT_FDCWD, path, None, None, flags, None)
        .map(Erased::from)
        .map_err(|e| log_debug_errno!(e, "Failed to read key file '{path}'"))?;
    let p = read_pem(lib, &rawkey, lib.PEM_read_bio_PrivateKey)?;
    lib.own(p, "Failed to parse PEM private key")
}

fn load_private_key(
    source: &KeySource,
    private_key: &str,
    request: Option<&AskPasswordRequest>,
) -> Result<Pkey> {
    let lib = libcrypto(LOG_DEBUG)?;
    if source.kind == KeySourceType::File {
        return openssl_load_private_key_from_file(lib, private_key).map(Pkey::new);
    }
    let name = source.source.as_deref().ok_or(Errno::EINVAL)?;
    let ui = request
        .map(|request| AskPasswordUi::new(lib, request))
        .transpose()?
        .flatten();
    let key = if source.kind == KeySourceType::Engine {
        load_key_from_engine(lib, name, private_key, ui.as_ref())
    } else {
        let what = (OSSL_STORE_INFO_PKEY, "private keys", "private key");
        load_from_provider(
            lib,
            name,
            private_key,
            ui.as_ref(),
            what,
            lib.OSSL_STORE_INFO_get1_PKEY,
        )
    };
    Ok(Pkey(key?, ui))
}

/// Reads a private key from a PEM file, or from where the engine or provider finds it. `request` says how to
/// ask for the PIN of a token, now or when the key is used. If there are several such keys, drop the last one
/// first.
pub fn openssl_load_private_key_with_request(
    source: &KeySource,
    private_key: &str,
    request: &AskPasswordRequest,
) -> Result<Pkey> {
    load_private_key(source, private_key, Some(request))
}

/// Like [`openssl_load_private_key_with_request()`], but the library itself asks for PINs on the terminal.
/// Upstream has nothing like it: agents and credentials do not work.
pub fn openssl_load_private_key(source: &KeySource, private_key: &str) -> Result<Pkey> {
    load_private_key(source, private_key, None)
}

fn to_der<T: Object>(
    object: &Owned<T>,
    convert: ToDer<T>,
    log_level: i32,
    what: &str,
) -> Result<Vec<u8>> {
    let mut der = null_mut();
    // SAFETY: the object is valid, and NULL has the library allocate the buffer.
    let size = unsafe { convert(object.p, &raw mut der) };
    let Ok(size) = usize::try_from(size) else {
        return Err(log_openssl_errors(
            object.lib,
            log_level,
            format_args!("{what}"),
        ));
    };
    // SAFETY: the buffer has the size that the library returned, and is ours.
    Ok(unsafe { object.lib.take_buffer(der, size) })
}

pub fn x509_to_der(certificate: &X509, log_level: i32) -> Result<Vec<u8>> {
    let convert = certificate.0.lib.i2d_X509;
    to_der(
        &certificate.0,
        convert,
        log_level,
        "Failed to convert X.509 certificate to DER",
    )
}

/// A detached PKCS#7 signature of `data` without any attributes, in DER.
pub fn pkcs7_sign_detached(
    certificate: &X509,
    private_key: &Pkey,
    data: &[u8],
    log_level: i32,
) -> Result<Vec<u8>> {
    let lib = certificate.0.lib;
    // SAFETY: all handles are valid during the call.
    let p = with_mem_bio(lib, data, |bio| unsafe {
        (lib.PKCS7_sign)(
            certificate.0.p,
            private_key.0.p,
            null_mut(),
            bio,
            PKCS7_FLAGS,
        )
    })?;
    if p.is_null() {
        return Err(log_openssl_errors(
            lib,
            log_level,
            format_args!("Failed to calculate PKCS7 signature"),
        ));
    }
    to_der(
        &Owned { p, lib },
        lib.i2d_PKCS7,
        log_level,
        "Failed to convert PKCS7 signature to DER",
    )
}

/// The public part of a key.
pub fn openssl_extract_public_key(private_key: &Pkey) -> Result<Pkey> {
    let lib = private_key.0.lib;
    let der = to_der(
        &private_key.0,
        lib.i2d_PUBKEY,
        LOG_DEBUG,
        "Failed to extract public key in DER format",
    )?;
    let mut t = der.as_ptr();
    // SAFETY: the pointer moves within the buffer, whose size it is.
    let p = unsafe { (lib.d2i_PUBKEY)(null_mut(), &raw mut t, int_len(&der)?.into()) };
    lib.own(p, "Failed to parse public key in DER format")
        .map(Pkey::new)
}

pub fn x509_get_pubkey(certificate: &X509) -> Result<Pkey> {
    let lib = certificate.0.lib;
    // SAFETY: the certificate is valid, and the key that is returned is ours.
    let p = unsafe { (lib.X509_get_pubkey)(certificate.0.p) };
    lib.own(p, "Failed to extract public key from X.509 certificate")
        .map(Pkey::new)
}

/// Whether the certificate has a good signature by this key. Says nothing about how strong it is.
pub fn x509_verify(certificate: &X509, issuer: &Pkey) -> bool {
    let lib = certificate.0.lib;
    // SAFETY: both are valid.
    let good = unsafe { (lib.X509_verify)(certificate.0.p, issuer.0.p) } == 1;
    if !good {
        lib.clear_errors();
    }
    good
}

/// A public key in DER, as in a certificate (SubjectPublicKeyInfo)
pub fn openssl_pubkey_from_der(der: &[u8]) -> Result<Pkey> {
    let lib = libcrypto(LOG_DEBUG)?;
    let mut t = der.as_ptr();
    // SAFETY: the pointer moves within the buffer, whose size it is.
    let p = unsafe { (lib.d2i_PUBKEY)(null_mut(), &raw mut t, int_len(der)?.into()) };
    lib.own(p, "Failed to parse public key in DER format")
        .map(Pkey::new)
}

/// A public EC key as PKCS#11 has it: `CKA_EC_PARAMS` (ECParameters) and `CKA_EC_POINT` (an octet string), both in DER.
/// The curve need not have a name.
pub fn ecc_pkey_from_params_point(mut params: &[u8], mut point: &[u8]) -> Result<Pkey> {
    use crate::pkcs7::der::{self, tlv};
    const OID_EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";

    let Some((_, _, params)) = der::read(&mut params) else {
        log_debug!("Unable to decode CKA_EC_PARAMS.");
        return Err(Errno::EINVAL);
    };
    let Some((der::OCTET_STRING, point, _)) = der::read(&mut point) else {
        log_debug!("Unable to decode CKA_EC_POINT.");
        return Err(Errno::EINVAL);
    };
    let algorithm = tlv(
        der::SEQUENCE,
        [&der::oid(OID_EC_PUBLIC_KEY)[..], params].concat(),
    );
    // The first byte of a bit string says how many bits are unused.
    let point = tlv(der::BIT_STRING, [&[0], point].concat());
    openssl_pubkey_from_der(&tlv(der::SEQUENCE, [algorithm, point].concat()))
}

/// The compressed form of a point on the curve that ECParameters in DER describe.
pub fn ecc_point_compress(params: &[u8], uncompressed_point: &[u8]) -> Result<Vec<u8>> {
    let lib = libcrypto(LOG_DEBUG)?;
    let mut t = params.as_ptr();
    // SAFETY: the pointer moves within the buffer, whose size it is.
    let group =
        unsafe { (lib.d2i_ECPKParameters)(null_mut(), &raw mut t, int_len(params)?.into()) };
    if group.is_null() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Unable to decode CKA_EC_PARAMS"
        ));
    }
    let group = Owned { p: group, lib };
    let point = ec_point_new(&group, "Failed to create EC_POINT")?;
    // SAFETY: the group and the point are valid, the size is that of the slice, and NULL has the library make the
    // BN_CTX that it needs.
    let r = unsafe {
        (lib.EC_POINT_oct2point)(
            group.p,
            point.p,
            uncompressed_point.as_ptr(),
            uncompressed_point.len(),
            null_mut(),
        )
    };
    if r != 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Unable to decode an uncompressed EC point"
        ));
    }
    ec_point_to_bytes(
        &group,
        &point,
        POINT_CONVERSION_COMPRESSED,
        LOG_ERR,
        "Failed to convert a EC point to compressed format",
    )
}

/// Whom the certificate is for, as text.
pub fn x509_get_subject_oneline(certificate: &X509) -> Result<String> {
    let lib = certificate.0.lib;
    // SAFETY: the certificate is valid.
    let name = unsafe { (lib.X509_get_subject_name)(certificate.0.p) };
    if name.is_null() {
        log_debug!("Failed to acquire X.509 subject name.");
        return Err(Errno::EBADMSG);
    }
    // SAFETY: the name is part of the certificate, and NULL has the library allocate the string.
    let s = unsafe { (lib.X509_NAME_oneline)(name, null_mut(), 0) };
    lib.check(
        !s.is_null(),
        "Failed to format X.509 subject name as string",
    )?;
    // SAFETY: the library has just made this string.
    let text = unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned();
    // SAFETY: the string is ours, and not used again.
    unsafe { (lib.CRYPTO_free)(s.cast(), c"".as_ptr(), 0) };
    Ok(text)
}

/// The SHA-256 digest of the certificate in DER
pub fn x509_fingerprint(certificate: &X509) -> Result<[u8; X509_FINGERPRINT_SIZE]> {
    let convert = certificate.0.lib.i2d_X509;
    to_der(
        &certificate.0,
        convert,
        LOG_DEBUG,
        "Unable to convert PEM certificate to DER format",
    )
    .map(sha256_direct)
}

/// A certificate in DER, `EBADMSG` if it is none. What comes after the certificate is ignored.
pub fn x509_from_der(der: &[u8]) -> Result<X509> {
    let lib = libcrypto(LOG_DEBUG)?;
    let mut t = der.as_ptr();
    // SAFETY: the pointer moves within the buffer, whose size it is.
    let p = unsafe { (lib.d2i_X509)(null_mut(), &raw mut t, int_len(der)?.into()) };
    lib.own(p, "Failed to parse X.509 certificate")
        .map(X509)
        .map_err(|_e| Errno::EBADMSG)
}

/// Whether two keys have the same public part
pub fn evp_pkey_eq(a: &Pkey, b: &Pkey) -> bool {
    // SAFETY: both keys are valid.
    unsafe { (a.0.lib.EVP_PKEY_eq)(a.0.p, b.0.p) == 1 }
}

#[cfg(test)]
mod tests {
    //! `src/test/test-crypto-util.c`, as far as there is a libcrypto.

    use sd_basic::hexdecoct::unhexmem;

    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        unhexmem(s).unwrap()
    }

    fn available() -> bool {
        let r = dlopen_libcrypto(LOG_DEBUG);
        if r.is_err() {
            eprintln!("libcrypto is not available, nothing tested");
        }
        r.is_ok()
    }

    #[test]
    fn digest_in_pieces() {
        if !available() {
            return;
        }
        let mut d = DigestContext::new("SHA256").unwrap();
        d.update(b"some ").unwrap();
        d.update(b"").unwrap();
        d.update(b"data").unwrap();
        assert_eq!(d.finish(), openssl_digest("SHA256", b"some data"));
        assert_eq!(DigestContext::new("waldo").err(), Some(Errno::EOPNOTSUPP));
    }

    #[test]
    fn openssl_pkey_from_pem() {
        if !available() {
            return;
        }
        let key_ecc = hex(
            "2d2d2d2d2d424547494e205055424c4943204b45592d2d2d2d2d0a4d466b77457759484b6f5a497a6a3043415159494b6f5a497a6a30444151634451674145726a6e4575424c73496c3972687068777976584e50686a346a426e500a44586e794a304b395579724e6764365335413532542b6f5376746b436a365a726c34685847337741515558706f426c532b7448717452714c35513d3d0a2d2d2d2d2d454e44205055424c4943204b45592d2d2d2d2d0a",
        );
        let pkey_ecc = openssl_pubkey_from_pem(&key_ecc).unwrap();
        assert_eq!(pkey_ecc.base_id(), EVP_PKEY_EC);
        let expected_x = hex("ae39c4b812ec225f6b869870caf5cd3e18f88c19cf0d79f22742bd532acd81de");
        let expected_y = hex("92e40e764fea12bed9028fa66b9788571b7c004145e9a01952fad1eab51a8be5");
        assert_eq!(
            ecc_pkey_to_curve_x_y(&pkey_ecc),
            Ok((NID_X9_62_PRIME256V1, expected_x, expected_y))
        );
        assert_eq!(
            openssl_pubkey_to_pem(&pkey_ecc).unwrap().as_bytes(),
            key_ecc
        );

        let key_rsa = hex(
            "2d2d2d2d2d424547494e205055424c4943204b45592d2d2d2d2d0a4d494942496a414e42676b71686b6947397730424151454641414f43415138414d49494243674b4341514541795639434950652f505852337a436f63787045300a6a575262546c3568585844436b472f584b79374b6d2f4439584942334b734f5a31436a5937375571372f674359363170697838697552756a73413464503165380a593445336c68556d374a332b6473766b626f4b64553243626d52494c2f6675627771694c4d587a41673342575278747234547545443533527a373634554650640a307a70304b68775231496230444c67772f344e67566f314146763378784b4d6478774d45683567676b73733038326332706c354a504e32587677426f744e6b4d0a5471526c745a4a35355244436170696e7153334577376675646c4e735851357746766c7432377a7637344b585165616d704c59433037584f6761304c676c536b0a79754774586b6a50542f735542544a705374615769674d5a6f714b7479563463515a58436b4a52684459614c47587673504233687a766d5671636e6b47654e540a65774944415141420a2d2d2d2d2d454e44205055424c4943204b45592d2d2d2d2d0a",
        );
        let pkey_rsa = openssl_pubkey_from_pem(&key_rsa).unwrap();
        assert_eq!(pkey_rsa.base_id(), EVP_PKEY_RSA);
        let expected_n = hex(
            "c95f4220f7bf3d7477cc2a1cc691348d645b4e5e615d70c2906fd72b2eca9bf0fd5c80772ac399d428d8efb52aeff80263ad698b1f22b91ba3b00e1d3f57bc638137961526ec9dfe76cbe46e829d53609b99120bfdfb9bc2a88b317cc0837056471b6be13b840f9dd1cfbeb85053ddd33a742a1c11d486f40cb830ff8360568d4016fdf1c4a31dc7030487982092cb34f36736a65e493cdd97bf0068b4d90c4ea465b59279e510c26a98a7a92dc4c3b7ee76536c5d0e7016f96ddbbcefef829741e6a6a4b602d3b5ce81ad0b8254a4cae1ad5e48cf4ffb140532694ad6968a0319a2a2adc95e1c4195c29094610d868b197bec3c1de1cef995a9c9e419e3537b",
        );
        let expected_e = hex("010001");
        assert_eq!(rsa_pkey_to_n_e(&pkey_rsa), Ok((expected_n, expected_e)));
    }

    /// Whether the signature is the one of `msg` itself, not of a digest.
    fn verify(pkey: &Pkey, sig: &[u8], msg: &[u8]) -> bool {
        type Init = unsafe extern "C" fn(*mut EVP_PKEY_CTX) -> c_int;
        type Verify =
            unsafe extern "C" fn(*mut EVP_PKEY_CTX, *const u8, usize, *const u8, usize) -> c_int;
        let lib = pkey.0.lib;
        // SAFETY: the types are those of the header, and all objects are valid.
        unsafe {
            let init = std::mem::transmute::<*mut c_void, Init>(symbol("EVP_PKEY_verify_init"));
            let verify = std::mem::transmute::<*mut c_void, Verify>(symbol("EVP_PKEY_verify"));
            let ctx = lib
                .own(
                    (lib.EVP_PKEY_CTX_new)(pkey.0.p, null_mut()),
                    "EVP_PKEY_CTX_new",
                )
                .unwrap();
            assert_eq!(init(ctx.p), 1);
            verify(ctx.p, sig.as_ptr(), sig.len(), msg.as_ptr(), msg.len()) == 1
        }
    }

    #[test]
    fn rsa_pkey_n_e() {
        if !available() {
            return;
        }
        let n = hex(
            "e3975a2124a7c9fe57752d106314ff62f6da731632eac221f1c0255bdcf2a34eeb21e3ab89ba8759ddad3b68be99463c7f03f3d004028a35e6f7c6596aeab2558d490f1e1c38aed2ff796bda8d6d55704eefb6ac55842dd6e606bb707f66acc02f0db2aed0dabab885bd0c850f1bdc8ac4b6bc1f74858db8ca2ab57a3d4217c091e9cd78727a2e36b8126ea629e81fecc69b0bea601000a6c0b749c5be16f53f4fa9f208a581d804234eb6526ba3fee9822d58d1ab9cac2761d7f630eb7ad6054dff0856d41aea219e1adfd87256aa1532202a070f4b1044e718d1f38bbc5a4b1fcb024f04afaafda5edeacfdf0d0bdf35c359acd059e3edb5024e588458f9b5",
        );
        let e = 0x10001_u32.to_be_bytes();
        let pkey = rsa_pkey_from_n_e(&n, &e).unwrap();
        let sig = hex(
            "14b53e0c6ad99a350c3d7811e8160f4ae03ad159815bb91bddb9735b833588df2eac221fbd3fc4ece0dd63bfaeddfdaf4ae67021e759f3638bc194836413414f54e8c4d01c9c37fa4488ea2ef772276b8a33822a53c97b1c35acfb4bc621cfb8fad88f0cf7d5491f05236886afbf9ed47f9469536482f50f74a20defa59d99676bed62a17b5eb98641df5a2f8080fa4b24f2749cc152fa65ba34c14022fcb27f1b36f52021950d7b9b6c3042c50b84cfb7d55a5f9235bfd58e1bf1f604eb93416c5fb5fd90cb68f1270dfa9daf67f52c604f62c2f2beee5e7e672b0e6e9833dd43dba99b77668540c850c9a81a5ea7aaf6297383e6135bd64572362333121fc7",
        );
        assert!(verify(&pkey, &sig, b"this is a secret"));
        assert!(!verify(&pkey, &hex("1234"), b"this is a secret"));
        assert_eq!(rsa_pkey_to_n_e(&pkey), Ok((n, vec![1, 0, 1])));
    }

    #[test]
    fn ecc_pkey_curve_x_y() {
        if !available() {
            return;
        }
        let x = hex("2830d2c8f65d3efbef12303b968b91692f8bd04045dcb8a9656374e4ae61d818");
        let y = hex("8a80750f76729defdcc2a4bc1a91c22e60109dd6e1ffde634a650a20bab172e9");
        let pkey = ecc_pkey_from_curve_x_y(NID_X9_62_PRIME256V1, &x, &y).unwrap();
        let sig = hex(
            "3045022100f6ca10f7ed57a020679899b26dd5ac5a1079265885e2a6477f527b6a3f02b5ca02207b550eb3e7b69360aff977f7f6afac99c3f28266b6c5338ce373f6b59263000a",
        );
        assert!(verify(&pkey, &sig, b"this is a secret"));
        assert!(!verify(&pkey, &hex("1234"), b"this is a secret"));
        assert_eq!(
            ecc_pkey_to_curve_x_y(&pkey),
            Ok((NID_X9_62_PRIME256V1, x, y))
        );
    }

    /// The highest byte of x is zero.
    #[test]
    fn ecc_pkey_curve_x_y_leading_zero() {
        if !available() {
            return;
        }
        let key = hex(
            "2d2d2d2d2d424547494e205055424c4943204b45592d2d2d2d2d0a4d485977454159484b6f5a497a6a3043415159464b34454541434944596741454147625a626d4a32534231424a4879633178674f7a4a646e67586767566254700a5a76515070516b54564779387362777677734872635a4871307a5a76782f316c4336787a5a64615648433147303835786c636c4a7770435a57685571576866730a2f6a70337a436d6e446a49754a79505735435148494930652b575a47706263490a2d2d2d2d2d454e44205055424c4943204b45592d2d2d2d2d0a",
        );
        let pkey = openssl_pubkey_from_pem(&key).unwrap();
        let expected_x = hex(
            "0066d96e6276481d41247c9cd7180ecc976781782055b4e966f40fa50913546cbcb1bc2fc2c1eb7191ead3366fc7fd65",
        );
        let expected_y = hex(
            "0bac7365d6951c2d46d3ce7195c949c290995a152a5a17ecfe3a77cc29a70e322e2723d6e42407208d1ef96646a5b708",
        );
        assert_eq!(
            ecc_pkey_to_curve_x_y(&pkey),
            Ok((NID_SECP384R1, expected_x, expected_y))
        );
    }

    /// The field is not a whole number of bytes wide, and x fits into one byte less.
    #[test]
    fn ecc_pkey_curve_x_y_p521() {
        if !available() {
            return;
        }
        let key = hex(
            "2d2d2d2d2d424547494e205055424c4943204b45592d2d2d2d2d0a4d4947624d42414742797147534d343941674547425375424241416a41344747414151416f527a475046566f7935437a474b6c385359757848345764365375470a4c66674135624d2b527258474c31794273584b443434366f4c30767530664e71717a6e667a456d3959395447634a394c385771784a3774325665514255466e460a6b6a2f49324137637a4843625a6b6b795753796656706e39666b70414542473166354c53464d7244667965664953324573353035334a366441434462796458550a435958353948514f4c443044794f3851734d6f3d0a2d2d2d2d2d454e44205055424c4943204b45592d2d2d2d2d0a",
        );
        let pkey = openssl_pubkey_from_pem(&key).unwrap();
        let expected_x = hex(
            "00a11cc63c5568cb90b318a97c498bb11f859de92b862df800e5b33e46b5c62f5c81b17283e38ea82f4beed1f36aab39dfcc49bd63d4c6709f4bf16ab127bb7655e4",
        );
        let expected_y = hex(
            "015059c5923fc8d80edccc709b664932592c9f5699fd7e4a401011b57f92d214cac37f279f212d84b39d39dc9e9d0020dbc9d5d40985f9f4740e2c3d03c8ef10b0ca",
        );
        assert_eq!(
            ecc_pkey_to_curve_x_y(&pkey),
            Ok((NID_SECP521R1, expected_x, expected_y))
        );
    }

    #[test]
    fn invalid() {
        if !available() {
            return;
        }
        let key = hex("2d2d2d2d2d424547494e205055424c4943204b45592d2d2d2d2d0a4d466b7b");
        assert_eq!(openssl_pubkey_from_pem(&key).err(), Some(Errno::EOPNOTSUPP));
    }

    #[test]
    fn digest_size_test() {
        if !available() {
            return;
        }
        for (alg, size) in [
            ("sha1", 20),
            ("sha-1", 20),
            ("sha224", 28),
            ("sha256", 32),
            ("sha384", 48),
            ("sha512", 64),
            ("sha-224", 28),
            ("sha2-224", 28),
            ("sha-256", 32),
            ("sha2-256", 32),
            ("sha-384", 48),
            ("sha2-384", 48),
            ("sha-512", 64),
            ("sha2-512", 64),
            ("sha3-224", 28),
            ("sha3-256", 32),
            ("sha3-384", 48),
            ("sha3-512", 64),
            ("sm3", 32),
            ("md5", 16),
        ] {
            assert_eq!(openssl_digest_size(alg), Ok(size), "{alg}");
            assert_eq!(
                openssl_digest_size(&alg.to_ascii_uppercase()),
                Ok(size),
                "{alg}"
            );
        }
        assert_eq!(openssl_digest_size("invalid.alg"), Err(Errno::EOPNOTSUPP));
    }

    #[test]
    fn digest_many() {
        if !available() {
            return;
        }
        let digest = |alg: &str, expect: &str, data: &[&[u8]]| {
            assert_eq!(openssl_digest_many(alg, data), Ok(hex(expect)));
        };
        let test: &[u8] = b"test";

        // Empty digests
        digest("SHA1", "da39a3ee5e6b4b0d3255bfef95601890afd80709", &[]);
        digest(
            "SHA256",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            &[],
        );
        digest(
            "SHA384",
            "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b",
            &[],
        );
        digest(
            "SHA512",
            "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e",
            &[],
        );

        digest("SHA1", "a94a8fe5ccb19ba61c4c0873d391e987982fbbd3", &[test]);
        digest(
            "SHA256",
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            &[test],
        );
        digest(
            "SHA384",
            "768412320f7b0aa5812fce428dc4706b3cae50e02a64caa16a782249bfe8efc4b7ef1ccb126255d196047dfedf17a0a9",
            &[test],
        );
        digest(
            "SHA512",
            "ee26b0dd4af7e749aa1a8ee3c10ae9923f618980772e473f8819a5d4940e0db27ac185f8a0e1d5f84f88bc887fd67b143732c304cc5fa9ad8e6f57f50028a8ff",
            &[test],
        );

        let h1 = hex(
            "e9ff2b6dfbc03b8dd0471a0f23840334e3ef51c64a325945524563c0375284a092751eca8d084fae22f74a104559a0ee8339d1845538481e674e6d31d4f63089",
        );
        let h2 = hex(
            "5b6e809933a1b8d5a4a6bb62e20b36ae82d9408141e7479d0aa067273bd2d04007fb1977bad549d54330a49ed98f82b495ba",
        );
        let h3 = hex("d2aeef94d7ba2a");
        let h4 = hex(
            "1557db45ded3e38c79b5bb25c83ade42fa7d13047ef1b9a0b21a3c2ab2d4eee5c75e2927ce643163addbda65331035850a436c0acffc723f419e1d1cbf04c9064e6d850580c0732a12600f9feb",
        );

        let i1 = &h1[..];
        let i2 = &h2[..];
        let i3 = &h3[..];
        let i4 = &h4[..];

        digest(
            "SHA1",
            "8e7c659a6331508b06adf98b430759dafb92fc43",
            &[i1, i2, i3, i4],
        );
        digest(
            "SHA256",
            "4d6be38798786a5500651c1a02d96aa010e9d7b2bece1695294cd396d456cde8",
            &[i1, i2, i3, i4],
        );
        digest(
            "SHA384",
            "82e6ec14f8d90f1ae1fd4fb7f415ea6fdb674515b13092e3e548a8d37a8faed30cda8ea613ec2a015a51bc578dacc995",
            &[i1, i2, i3, i4],
        );
        digest(
            "SHA512",
            "21fe5beb15927257a9143ff59010e51d4c65c7c5237b0cd9a8db3c3fabe429be3a0759f9ace3cdd70f6ea543f998bec9bc3308833d70aa1bd380364de872a62c",
            &[i1, i2, i3, i4],
        );

        digest(
            "SHA256",
            "0e0ed67d6717dc08dd6f472f6c35107a92b8c2695dcba344b884436f97a9eb4d",
            &[i1, i1, i1, i4],
        );

        digest(
            "SHA256",
            "8fe8b8d1899c44bfb82e1edc4ff92642db5b2cb25c4210ea06c3846c757525a8",
            &[i1, i1, i1, i4, i4, i4, i4, i3, i3, i2],
        );
    }

    #[test]
    fn hmac_many() {
        if !available() {
            return;
        }
        let hmac = |alg: &str, key: &str, expect: &str, data: &[&[u8]]| {
            let (key, expect) = (hex(key), hex(expect));
            if data.len() < 2 {
                let data = data.first().copied().unwrap_or_default();
                assert_eq!(openssl_hmac(alg, &key, data).unwrap()[..], expect);
            }
            assert_eq!(openssl_hmac_many(alg, &key, data).unwrap()[..], expect);
        };
        let key1 = "760eb6845073862c1914c6d188bf8214"; // pragma: allowlist secret
        let key2 = "0628d1a5f83fce99779e12e2336d87046d42d74b755f00d9f72350668860fd00"; // pragma: allowlist secret
        let key3 = "b61158912b76348c54f104629924be4178b8a9c9459c3a6e9daa1885445a61fccc1aa0f749c31f3ade4e227f64dd0e86a94b25c2e181f044af22d0a8c07074c3";
        let test: &[u8] = b"test";

        // Empty digests
        hmac(
            "SHA1",
            key1,
            "EB9725FC9A99A652C3171E0863984AC42461F88B",
            &[],
        );
        hmac(
            "SHA256",
            key1,
            "82A15D4DD5F583CF8F06D3E447DF0FDFF95A24E29229934B48BD0A5B4E0ADC85",
            &[],
        );
        hmac(
            "SHA384",
            key1,
            "C60F15C4E18736750D91095ADA148C4179825A487CCA3AE047A2FB94F85A5587AB6AF57678AA79715FEF848129C108C3",
            &[],
        );
        hmac(
            "SHA512",
            key1,
            "2B10DC9BFC0349400F8965482EA149C1C51C865BB7B16097623F41C14CF6C8A678724BFAE0CE842EED899C12CC17B5D8C4287F72BE788532FE7CF0BE2EBCD447",
            &[],
        );

        hmac(
            "SHA1",
            key2,
            "F9AA74F129681E91807EB264EA6E1B5C5F9B4CFD",
            &[],
        );
        hmac(
            "SHA256",
            key2,
            "B4ADEBF8B3044A5B0668B742C0A49B61D8380F89938C84794C92567F5A33CC7D",
            &[],
        );
        hmac(
            "SHA384",
            key2,
            "E5EACAB7A13CF5BE60FA228D771E183CD6E57536BB9EAFC34A6BB52B1B1324BD6FB8A1713F91EC040790AE97F5672D53",
            &[],
        );
        hmac(
            "SHA512",
            key2,
            "75A597D83A6270FC3204DE741E76DEFCF42D3E1812C71E41EEA8C0F23C07315822E83BE8B54705CB00FEF4CE1BAF80E3975414925C83BF3719CEBC27DD133F7D",
            &[],
        );

        hmac(
            "SHA1",
            key3,
            "4B8EACB3C3935ACC8C58995C89F16020FC993569",
            &[],
        );
        hmac(
            "SHA256",
            key3,
            "520E8C0323A1994D58EF5456611BCB6CD701399B24F8FBA0B5A3CD3186780E8E",
            &[],
        );
        hmac(
            "SHA384",
            key3,
            "52ADAF691EFDC377B7349EAA45EE1BFAFA27CAC1FFE08B942C80426D1CA9F3464E3A71D611DA0B415435E82D6EE9F34A",
            &[],
        );
        hmac(
            "SHA512",
            key3,
            "22D8C17BAF591E07CD2BD58A1B3D76D5904EC45C9099F0171A243F07611E25208A395833BC3F9BBD425636FD8D574BE1A1A367DCB6C40AD3C06E2B57E8FD2729",
            &[],
        );

        // test message
        hmac(
            "SHA1",
            key2,
            "DEE6313BE6391523D0B2B326890F13A65F3965B2",
            &[test],
        );
        hmac(
            "SHA256",
            key2,
            "496FF3E9DA52B2B490CD5EAE23457F8A33E61AB7B42F6E6374B7629CFBE1FCED",
            &[test],
        );
        hmac(
            "SHA384",
            key2,
            "F5223F750D671453CA6159C1354242DB13E0189CB79AC73E4964F623181B00C811A596F7CE3408DDE06B96C6D792F41E",
            &[test],
        );
        hmac(
            "SHA512",
            key2,
            "8755A8B0D85D89AFFE7A15702BBA0F835CDE454334EC952ED777A30035D6BD9407EA5DF8DCB89814C1DF7EE215022EA68D9D2BC4E4B299CD6F55CD60C269A706",
            &[test],
        );

        let h1 = hex(
            "e9ff2b6dfbc03b8dd0471a0f23840334e3ef51c64a325945524563c0375284a092751eca8d084fae22f74a104559a0ee8339d1845538481e674e6d31d4f63089",
        );
        let h2 = hex(
            "5b6e809933a1b8d5a4a6bb62e20b36ae82d9408141e7479d0aa067273bd2d04007fb1977bad549d54330a49ed98f82b495ba",
        );
        let h3 = hex("d2aeef94d7ba2a");
        let h4 = hex(
            "1557db45ded3e38c79b5bb25c83ade42fa7d13047ef1b9a0b21a3c2ab2d4eee5c75e2927ce643163addbda65331035850a436c0acffc723f419e1d1cbf04c9064e6d850580c0732a12600f9feb",
        );

        let i1 = &h1[..];
        let i2 = &h2[..];
        let i3 = &h3[..];
        let i4 = &h4[..];

        hmac(
            "SHA1",
            key2,
            "28C041532012BFF1B7C87B2A15A8C43EB8037D27",
            &[i1, i2, i3, i4],
        );
        hmac(
            "SHA256",
            key2,
            "F8A1FBDEE3CD383EA2B4940A3C8E72F443DB5B247016C9F84E2D2FEF3C5A0A23",
            &[i1, i2, i3, i4],
        );
        hmac(
            "SHA384",
            key2,
            "4D2AB0516F1F5C73BD0761407E0AF42361C1CAE761685FC65D1199598315EE3DCA4DB88E4D96FB06C2DA215A33FA9CE9",
            &[i1, i2, i3, i4],
        );
        hmac(
            "SHA512",
            key2,
            "E9BF8FC6FDE75FD5E4EF2DF399EE675C57B60C59A7B331F30535FDE68D8072185552E9A8BFA2008C52437F1BCC1472D16FBCF2A77C37339752938E42D2642150",
            &[i1, i2, i3, i4],
        );

        hmac(
            "SHA256",
            key3,
            "94D4E4B55368A533F6A7FDCC3B93E1F283BB1CA387BB5D14FAFF44A009EDF040",
            &[i1, i1, i1, i4],
        );

        hmac(
            "SHA256",
            key3,
            "5BE1F4D9C2AFAA2BB3F58FCE967BC7D3084BB8F512659875BDA634991145B0F0",
            &[i1, i1, i1, i4, i4, i4, i4, i3, i3, i2],
        );
    }

    #[test]
    fn kdf_kb_hmac_derive_test() {
        if !available() {
            return;
        }
        let key = hex("d7ac57124f28371eacaec475b74869d26b4cd64586412a607ce0a9e0c63d468c");
        let info = hex("6721a2012d9554f5a64593ed3eaa8fe15e6a21e1c8c8736ea4d234eb55b9e31a");
        let expected = hex(
            "A9DA9CEEB9578DBE7DD2862F82898B086E85FF2D10C4E8EC5BD99D0D7F003A2DE1574EB4BD789C03EF5235259BCB3A009DA303EA4DB4CA6BF507DB7C5A063279",
        );
        let salt = Some(&b"salty chocolate"[..]);
        let derived =
            kdf_kb_hmac_derive("COUNTER", "SHA256", Some(&key), salt, Some(&info), None, 64);
        assert_eq!(derived.unwrap()[..], expected);
    }

    #[test]
    fn kdf_ss_derive_test() {
        if !available() {
            return;
        }
        let check = |key: &str, salt: &str, info: &str, expected: &str| {
            let (key, salt, info, expected) = (hex(key), hex(salt), hex(info), hex(expected));
            let derived = kdf_ss_derive("SHA256", &key, Some(&salt), Some(&info), expected.len());
            assert_eq!(derived.unwrap()[..], expected);
        };
        check(
            "01166ad6b05d1fad8cdb50d1902170e9",
            "feea805789dc8d0b57da5d4d61886b1a",
            "af4cb6d1d0a996e21e3788584165e2ae",
            "46CECAB4544E11EF986641BA6F843FAFFD111D3974C34E3B9592311E8579C6BD",
        );

        check(
            "d1c39e37260d79d6e766f1d1412c4b61fc0801db469b97c897b0fbcaebea5178",
            "b75e3b65d1bb845dee581c7e14cfebc6e882946e90273b77ebe289faaf7de248",
            "ed25a0043d6c1eb28296da1f9ab138dafee18f4c937bfc43601d4ee6e7634199",
            "30EB1A1E9DEA7DE4DDB8F3FDF50A01E3",
        );
        // Same inputs as above, but derive more bytes
        check(
            "d1c39e37260d79d6e766f1d1412c4b61fc0801db469b97c897b0fbcaebea5178",
            "b75e3b65d1bb845dee581c7e14cfebc6e882946e90273b77ebe289faaf7de248",
            "ed25a0043d6c1eb28296da1f9ab138dafee18f4c937bfc43601d4ee6e7634199",
            "30EB1A1E9DEA7DE4DDB8F3FDF50A01E30581D606C1228D98AFF691DF743AC2EE9D99EFD2AE1946C079AA18C9524877FA65D5065F0DAED058AB3416AF80EB2B73",
        );
    }

    #[test]
    fn kdf_hkdf_derive_test() {
        if !available() {
            return;
        }
        let check = |digest: &str, key: &str, salt: &str, info: &str, expected: &str| {
            let (key, salt, info, expected) = (hex(key), hex(salt), hex(info), hex(expected));
            let derived = kdf_hkdf_derive(digest, &key, &salt, &info, expected.len());
            assert_eq!(derived.unwrap()[..], expected);
        };
        // RFC 5869, Appendix A.1
        check(
            "SHA256",
            "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b",
            "000102030405060708090a0b0c",
            "f0f1f2f3f4f5f6f7f8f9",
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865",
        );

        // How the kernel derives the identifier of an fscrypt v2 master key: no salt, and the info is
        // "fscrypt", a NUL and HKDF_CONTEXT_KEY_IDENTIFIER.
        let fscrypt_info_hex = "667363727970740001";
        check(
            "SHA512",
            "00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
            "",
            fscrypt_info_hex,
            "69d7f347a3ca7bfa3e0c1d84e476d050",
        );

        check(
            "SHA512",
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f",
            "",
            fscrypt_info_hex,
            "8699c2c53707405da5aba5ae4d8583c0",
        );

        check(
            "SHA512",
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
            "",
            fscrypt_info_hex,
            "37d7d76a59400083289c185526730d34",
        );

        check(
            "SHA512",
            "73797374656d642d686f6d6564207632207465737420766563746f72206b65790000000000000000000000000000000000000000000000000000000000000000",
            "",
            fscrypt_info_hex,
            "ab8550968fca25b08222de0ffb7b2986",
        );
    }

    /// The vectors are those of the GCM specification (test case 14) and of RFC 7914's authors for SHA-512.
    #[test]
    fn decryption_and_pbkdf2() {
        if !available() {
            return;
        }
        let mut tag = [0; 16];
        let gcm = "aes-256-gcm";
        let encrypted = openssl_aead_encrypt(gcm, &[0; 32], &[0; 12], &[0; 16], &mut tag).unwrap();
        assert_eq!(hexmem(&encrypted), "cea7403d4d606b6e074ec5d3baf39d18");
        assert_eq!(hexmem(tag), "d0d1c8a799996bf0265b98b5d48ab919");
        let decrypt =
            |key: &[u8], data: &[u8]| openssl_aead_decrypt(gcm, key, &[0; 12], data, &tag);
        assert_eq!(&*decrypt(&[0; 32], &encrypted).unwrap().unwrap(), &[0; 16]);
        assert!(decrypt(&[1; 32], &encrypted).unwrap().is_none());
        assert!(decrypt(&[0; 32], &[0; 16]).unwrap().is_none());

        assert_eq!(openssl_cipher_lengths("aes-256-xts"), Ok((64, 16)));
        assert_eq!(
            openssl_cipher_lengths("aes-256-none"),
            Err(Errno::EOPNOTSUPP)
        );
        let key: Vec<u8> = (0..64).collect();
        let encrypted =
            openssl_encrypt("aes-256-xts", &key, &[7; 16], b"more than one block").unwrap();
        let decrypted = openssl_decrypt("aes-256-xts", &key, &[7; 16], &encrypted).unwrap();
        assert_eq!(&*decrypted, b"more than one block");

        let derived = openssl_pbkdf2_hmac("SHA512", b"password", b"salt", 1, 64).unwrap();
        assert_eq!(
            hexmem(&*derived),
            "867f70cf1ade02cff3752599a3a53dc4af34c7a669815ae5d513554e1c8cf252\
             c02d470a285a0501bad999bfe943c08f050235d7d68b1da55e63f73b60a57fce"
        );
    }

    #[test]
    fn openssl_cipher_test() {
        if !available() {
            return;
        }
        let check =
            |alg: &str, bits, mode: &str, key: &str, iv: &str, data: &[&[u8]], expected: &str| {
                let (key, iv, expected) = (hex(key), hex(iv), hex(expected));
                if data.len() < 2 {
                    let data = data.first().copied().unwrap_or_default();
                    assert_eq!(
                        openssl_cipher(alg, bits, mode, &key, &iv, data).unwrap(),
                        expected
                    );
                }
                assert_eq!(
                    openssl_cipher_many(alg, bits, mode, &key, &iv, data).unwrap(),
                    expected
                );
            };
        let data: [&[u8]; 6] = [b"my", b" ", b"secret", b" ", b"text", b"!"];

        check(
            "aes",
            256,
            "cfb",
            "32c62bbaeb0decc5c874b8e0148f86475b5bb10a36f7078a75a6f11704c2f06a",
            "",
            &data,
            "bd4a46f8762bf4bef4430514aaec5e",
        );

        check(
            "aes",
            256,
            "cfb",
            "32c62bbaeb0decc5c874b8e0148f86475b5bb10a36f7078a75a6f11704c2f06a",
            "00000000000000000000000000000000",
            &data,
            "bd4a46f8762bf4bef4430514aaec5e",
        );

        check(
            "aes",
            256,
            "cfb",
            "32c62bbaeb0decc5c874b8e0148f86475b5bb10a36f7078a75a6f11704c2f06a",
            "9088fd5c4ad9b9419eced86283021a59",
            &data,
            "6dfbf8dc972f9a462ad7427a1fa41a",
        );

        check(
            "aes",
            256,
            "cfb",
            "32c62bbaeb0decc5c874b8e0148f86475b5bb10a36f7078a75a6f11704c2f06a",
            "",
            &data[2..3],
            "a35605f9763c",
        );

        check(
            "aes",
            256,
            "cfb",
            "32c62bbaeb0decc5c874b8e0148f86475b5bb10a36f7078a75a6f11704c2f06a",
            "",
            &[],
            "",
        );

        check(
            "aes",
            128,
            "cfb",
            "b8fe4b89f6f25dd58cadceb68c99d508",
            "",
            &data,
            "9c0fe3abb904ab419d950ae00c93a1",
        );

        check(
            "aes",
            128,
            "cfb",
            "b8fe4b89f6f25dd58cadceb68c99d508",
            "00000000000000000000000000000000",
            &data,
            "9c0fe3abb904ab419d950ae00c93a1",
        );

        check(
            "aes",
            128,
            "cfb",
            "b8fe4b89f6f25dd58cadceb68c99d508",
            "9088fd5c4ad9b9419eced86283021a59",
            &data,
            "e765617aceb1326f5309008c14f4e1",
        );

        check(
            "aes",
            128,
            "cfb",
            "b8fe4b89f6f25dd58cadceb68c99d508",
            "",
            &[],
            "",
        );

        check(
            "aes",
            128,
            "cfb",
            "b8fe4b89f6f25dd58cadceb68c99d508",
            "00000000000000000000000000000000",
            &[],
            "",
        );
        assert_eq!(
            openssl_cipher("aes", 128, "cfb", &[0; 15], &[], b"x"),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            openssl_cipher("aes", 128, "cfb", &[0; 16], &[0; 15], b"x"),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            openssl_cipher("aes", 129, "cfb", &[0; 32], &[], b"x"),
            Err(Errno::EOPNOTSUPP)
        );
    }

    #[test]
    fn ec_key_of_a_token() {
        if !available() {
            return;
        }
        // prime256v1, by name
        let params = hex("06082a8648ce3d030107");
        let x = hex("8dd2eb3a38bda0ee5fa1bb1b9cb8d5ddcb0fd0e8d1e4b1a5a3c1f8f7e0a4b6c2");
        let key = ecc_pkey_new(NID_X9_62_PRIME256V1).unwrap();
        let (_, kx, ky) = ecc_pkey_to_curve_x_y(&key).unwrap();
        let point = [&[4][..], &kx, &ky].concat();
        let octets = crate::pkcs7::der::tlv(crate::pkcs7::der::OCTET_STRING, &point);
        let public = ecc_pkey_from_params_point(&params, &octets).unwrap();
        assert!(evp_pkey_eq(&key, &public));

        let compressed = ecc_point_compress(&params, &point).unwrap();
        assert_eq!(compressed, [&[2 + (ky[31] & 1)][..], &kx].concat());

        assert_eq!(
            ecc_pkey_from_params_point(&[], &octets).err(),
            Some(Errno::EINVAL)
        );
        // Without the OCTET STRING around it. A point of `key` will not do: its next byte may pass for a length, 0xff never does.
        let bare = [&[4, 0xff][..], &x, &x[1..]].concat();
        assert_eq!(
            ecc_pkey_from_params_point(&params, &bare).err(),
            Some(Errno::EINVAL)
        );
        // Not on the curve
        assert_eq!(
            ecc_point_compress(&params, &[&[4][..], &x, &x].concat()),
            Err(Errno::EINVAL)
        );
        assert_eq!(ecc_point_compress(b"x", &point), Err(Errno::EINVAL));
    }

    #[test]
    fn ecc_ecdh_test() {
        if !available() {
            return;
        }
        let [a, b, c] = std::array::from_fn(|_| ecc_pkey_new(NID_X9_62_PRIME256V1).unwrap());
        let ecdh = |private: &Pkey, peer: &Pkey| ecc_ecdh(private, peer).unwrap();
        assert_eq!(ecdh(&a, &b)[..], ecdh(&b, &a)[..]);
        assert_eq!(ecdh(&a, &c)[..], ecdh(&c, &a)[..]);
        assert_ne!(ecdh(&a, &c)[..], ecdh(&a, &b)[..]);
    }

    #[test]
    fn string_hashsum_test() {
        if !available() {
            return;
        }
        assert_eq!(
            string_hashsum("asdf", "SHA224").unwrap(),
            "7872a74bcbf298a1e77d507cd95d4f8d96131cbbd4cdfc571e776c8a"
        );
        assert_eq!(
            string_hashsum("asdf", "SHA256").unwrap(),
            "f0e4c2f76c58916ec258f246851bea091d14d4247a2fc3e18694461b1816e13b"
        );
        assert_eq!(
            string_hashsum("", "SHA224").unwrap(),
            "d14a028c2a3a2bc9476102bb288234c415a2b01f828ea62ac5b3e42f"
        );
        assert_eq!(
            string_hashsum("", "SHA256").unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    /// Password and salt of RFC 9106, Section 5.3, but no secret and no associated data: what
    /// `openssl kdf` calculates.
    #[test]
    fn kdf_argon2id_derive_test() {
        if !available() || !dlopen_libcrypto_has_argon2id() {
            return;
        }
        let p = Argon2IdParameters {
            memcost_bytes: 32 * 1024,
            iterations: 3,
            lanes: 4,
        };
        let derived = kdf_argon2id_derive(&[1; 32], &[2; 16], &p, 32).unwrap();
        assert_eq!(
            derived[..],
            hex("03aab965c12001c9d7d0d2de33192c0494b684bb148196d73c1df1acaf6d0c2e")
        );
        let p = Argon2IdParameters {
            memcost_bytes: 8 * 1024,
            iterations: 1,
            lanes: 1,
        };
        assert_eq!(
            kdf_argon2id_derive(b"password", b"somesalt", &p, 64)
                .unwrap()
                .len(),
            64
        );
        let p = Argon2IdParameters {
            memcost_bytes: u64::MAX,
            ..p
        };
        assert_eq!(
            kdf_argon2id_derive(b"password", b"somesalt", &p, 64).err(),
            Some(Errno::EINVAL)
        );
    }

    #[test]
    fn sign_and_extract() {
        if !available() {
            return;
        }
        let ec = ecc_pkey_new(NID_X9_62_PRIME256V1).unwrap();
        let public = openssl_extract_public_key(&ec).unwrap();
        assert!(evp_pkey_eq(&ec, &public));
        assert!(!evp_pkey_eq(
            &ec,
            &ecc_pkey_new(NID_X9_62_PRIME256V1).unwrap()
        ));
        let sig = digest_and_sign(Some("SHA256"), &ec, b"some data").unwrap();
        assert!(verify(
            &public,
            &sig,
            &openssl_digest("SHA256", b"some data").unwrap()
        ));
        assert!(digest_and_sign(Some("SHA256"), &public, b"some data").is_err());
        assert_eq!(
            digest_and_sign(Some("nonsense"), &ec, b""),
            Err(Errno::EOPNOTSUPP)
        );

        let (_, x, y) = ecc_pkey_to_curve_x_y(&ec).unwrap();
        let point = [&[4], &x[..], &y].concat();
        assert_eq!(
            pubkey_fingerprint(&ec, "sha256").unwrap(),
            sha256_direct(point)
        );

        let ed25519 = Pkey::generate_ed25519().unwrap();
        assert_eq!(digest_and_sign(None, &ed25519, b"").unwrap().len(), 64);
        assert!(digest_and_sign(Some("SHA256"), &ed25519, b"").is_err());
        let read = Pkey::from_pem(&ed25519.to_pem().unwrap()).unwrap().unwrap();
        assert!(evp_pkey_eq(&ed25519, &read));
        assert!(Pkey::from_pem(b"nothing").unwrap().is_none());
        assert_eq!(
            pkey_generate_volume_keys(&ed25519, None).err(),
            Some(Errno::EOPNOTSUPP)
        );
        assert_eq!(rsa_pkey_to_suitable_key_size(&ed25519), Err(Errno::EBADMSG));
    }

    const CERTIFICATE: &str = "\
-----BEGIN CERTIFICATE-----\n\
MIIBQTCB6aADAgECAhQyBYKcwyzeP5z9pX+cNaOZp7pUsDAKBggqhkjOPQQDAjAP\n\
MQ0wCwYDVQQDDAR0ZXN0MCAXDTI2MTIyNjIxNTYxNloYDzIxMjYxMjAyMjE1NjE2\n\
WjAPMQ0wCwYDVQQDDAR0ZXN0MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAERcjR\n\
8br/WXKa9qoAfRgqPbRmGz343JVCsSNvjQXEC3F1U8/b83SrP0/0WRQ/cwatHB97\n\
urPUkmHd5Hwj9tNMj6MhMB8wHQYDVR0OBBYEFKast012wPtlDsm6Pp4tS1GqHZZE\n\
MAoGCCqGSM49BAMCA0cAMEQCIAlzm7qNA9ToYWznpAwV6fMl+gJQpbwJGudebq+u\n\
SjhuAiACM9Gl2DEIvGEC5jLjCrCfHKFbm6Da6UGNJFmtYimNWg==\n\
-----END CERTIFICATE-----\n\
";

    #[test]
    fn certificate() {
        if !available() {
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("test-crypto-util-cert-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("cert.pem").into_os_string().into_string().unwrap();
        std::fs::write(&path, CERTIFICATE).unwrap();

        let certificate =
            openssl_load_x509_certificate(&CertificateSource::default(), &path).unwrap();
        // What `openssl x509 -fingerprint -sha256` prints
        let fingerprint = hex("350e9d1f0954f010f257cff3a673909c13b254a1a20f4ca045cfd5a24ffcb485");
        assert_eq!(x509_fingerprint(&certificate).unwrap()[..], fingerprint);

        let source = parse_openssl_certificate_source_argument("provider:default").unwrap();
        let provided = openssl_load_x509_certificate(&source, &format!("file:{path}")).unwrap();
        assert_eq!(x509_fingerprint(&provided).unwrap()[..], fingerprint);
        let missing = openssl_load_x509_certificate(&source, &format!("file:{path}.missing"));
        assert_eq!(missing.err(), Some(Errno::ENOENT));

        let mut der = x509_to_der(&certificate, LOG_DEBUG).unwrap();
        der.push(0);
        let parsed = x509_from_der(&der).unwrap();
        assert_eq!(x509_fingerprint(&parsed).unwrap()[..], fingerprint);
        assert_eq!(x509_from_der(&der[1..]).err(), Some(Errno::EBADMSG));

        let public = x509_get_pubkey(&certificate).unwrap();
        assert!(evp_pkey_eq(&public, &x509_get_pubkey(&parsed).unwrap()));
        assert_eq!(
            ecc_pkey_to_curve_x_y(&public).unwrap().0,
            NID_X9_62_PRIME256V1
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn symbol(name: &str) -> *mut c_void {
        let library = ["libcrypto.so.4", "libcrypto.so.3"]
            .iter()
            .find_map(|f| Library::open(f).ok())
            .unwrap();
        library.symbol(name, LOG_DEBUG).unwrap()
    }

    /// The label includes the NUL here.
    fn rsa_oaep_decrypt(
        pkey: &Pkey,
        digest_alg: &str,
        label: Option<&[u8]>,
        data: &[u8],
    ) -> Option<Vec<u8>> {
        type Init = unsafe extern "C" fn(*mut EVP_PKEY_CTX) -> c_int;
        type Decrypt =
            unsafe extern "C" fn(*mut EVP_PKEY_CTX, *mut u8, *mut usize, *const u8, usize) -> c_int;
        let lib = pkey.0.lib;
        let md = fetch_digest(lib, digest_alg).unwrap();
        // SAFETY: the types are those of the header, all objects are valid, and the context owns the label.
        unsafe {
            let init = std::mem::transmute::<*mut c_void, Init>(symbol("EVP_PKEY_decrypt_init"));
            let decrypt = std::mem::transmute::<*mut c_void, Decrypt>(symbol("EVP_PKEY_decrypt"));
            let ctx = lib
                .own(
                    (lib.EVP_PKEY_CTX_new)(pkey.0.p, null_mut()),
                    "EVP_PKEY_CTX_new",
                )
                .unwrap();
            assert_eq!(init(ctx.p), 1);
            assert_eq!(
                (lib.EVP_PKEY_CTX_set_rsa_padding)(ctx.p, RSA_PKCS1_OAEP_PADDING),
                1
            );
            assert_eq!((lib.EVP_PKEY_CTX_set_rsa_oaep_md)(ctx.p, md.p), 1);
            if let Some(label) = label {
                let p = libc::malloc(label.len());
                p.copy_from_nonoverlapping(label.as_ptr().cast(), label.len());
                assert_eq!(
                    (lib.EVP_PKEY_CTX_set0_rsa_oaep_label)(ctx.p, p, label.len() as c_int),
                    1
                );
            }
            let mut out = vec![0; 1024];
            let mut size = out.len();
            let r = decrypt(
                ctx.p,
                out.as_mut_ptr(),
                &raw mut size,
                data.as_ptr(),
                data.len(),
            );
            out.truncate(size);
            (r == 1).then_some(out)
        }
    }

    fn rsa_pkey_new() -> Pkey {
        let lib = libcrypto(LOG_DEBUG).unwrap();
        let mut pkey = null_mut();
        // SAFETY: the context is valid.
        unsafe {
            let ctx = (lib.EVP_PKEY_CTX_new_id)(EVP_PKEY_RSA, null_mut());
            let ctx = lib.own(ctx, "EVP_PKEY_CTX_new_id").unwrap();
            assert_eq!((lib.EVP_PKEY_keygen_init)(ctx.p), 1);
            assert_eq!((lib.EVP_PKEY_keygen)(ctx.p, &raw mut pkey), 1);
        }
        lib.own(pkey, "EVP_PKEY_keygen").map(Pkey::new).unwrap()
    }

    #[test]
    fn rsa_oaep() {
        if !available() {
            return;
        }
        let private = rsa_pkey_new();
        let public = openssl_extract_public_key(&private).unwrap();
        let encrypted =
            rsa_oaep_encrypt_bytes(&public, "sha256", Some("DUPLICATE"), b"seed").unwrap();
        let decrypt = |label| rsa_oaep_decrypt(&private, "sha256", label, &encrypted);
        assert_eq!(decrypt(Some(b"DUPLICATE\0")).unwrap(), b"seed");
        assert!(decrypt(Some(b"DUPLICATE")).is_none());
        assert!(decrypt(None).is_none());
        let with = |digest_alg, label| rsa_oaep_encrypt_bytes(&public, digest_alg, label, b"seed");
        assert_eq!(with("sha256", Some("DUPLICATE\0")), Err(Errno::EINVAL));
        assert_eq!(with("nonsense", None), Err(Errno::EOPNOTSUPP));
        assert_eq!(
            rsa_oaep_decrypt(&private, "sha1", None, &with("sha1", None).unwrap()).unwrap(),
            b"seed"
        );
    }

    #[test]
    fn volume_keys() {
        if !available() {
            return;
        }
        let private = rsa_pkey_new();
        for (alg, used) in [(None, "sha1"), (Some("SHA256"), "sha256")] {
            let (key, saved) = pkey_generate_volume_keys(&private, alg).unwrap();
            assert_eq!(key.len(), 2048 / 8 / 2);
            assert_eq!(
                rsa_oaep_decrypt(&private, used, None, &saved).unwrap(),
                key[..]
            );
        }

        let private = ecc_pkey_new(NID_SECP384R1).unwrap();
        let (key, saved) = pkey_generate_volume_keys(&private, None).unwrap();
        assert_eq!((saved[0], saved.len()), (4, 1 + 2 * 48));
        let peer = ecc_pkey_from_curve_x_y(NID_SECP384R1, &saved[1..49], &saved[49..]).unwrap();
        assert_eq!(ecc_ecdh(&private, &peer).unwrap()[..], key[..]);
    }

    /// An encrypted key that a provider reads: the password comes from a credential through ask-password.
    #[test]
    fn provider_asks_for_pin() {
        const DIRECTORY: &str = "TEST_CRYPTO_UTIL_DIRECTORY";
        if !available() {
            return;
        }
        let Some(dir) = std::env::var_os(DIRECTORY).map(std::path::PathBuf::from) else {
            // The environment is that of all tests, so that it takes a process of its own to change it.
            let dir =
                std::env::temp_dir().join(format!("test-crypto-util-pin-{}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["crypto_util::tests::provider_asks_for_pin", "--exact"])
                .env(DIRECTORY, &dir)
                .env("CREDENTIALS_DIRECTORY", &dir)
                .status()
                .unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            assert!(status.success());
            return;
        };

        let lib = libcrypto(LOG_DEBUG).unwrap();
        let key = ecc_pkey_new(NID_X9_62_PRIME256V1).unwrap();
        // SAFETY: the cipher and the key are valid, and the password has this length.
        let pem = unsafe {
            let cipher = (lib.EVP_CIPHER_fetch)(null_mut(), c"AES-256-CBC".as_ptr(), null());
            let cipher = lib.own(cipher, "EVP_CIPHER_fetch").unwrap();
            let (p, password) = (key.0.p, b"geheim");
            write_pem(lib, "PEM_write_bio_PrivateKey", |bio| {
                (lib.PEM_write_bio_PrivateKey)(
                    bio,
                    p,
                    cipher.p.cast(),
                    password.as_ptr(),
                    6,
                    null(),
                    null_mut(),
                )
            })
        };
        std::fs::write(dir.join("key.pem"), pem.unwrap()).unwrap();
        std::fs::write(dir.join("right"), "geheim").unwrap();
        std::fs::write(dir.join("wrong"), "falsch").unwrap();

        let uri = format!("file:{}/key.pem", dir.display());
        let source = parse_openssl_key_source_argument("provider:default").unwrap();
        let load = |credential| {
            let request = AskPasswordRequest {
                credential: Some(credential),
                ..Default::default()
            };
            openssl_load_private_key_with_request(&source, &uri, &request)
        };
        let ui = lib.ui.as_ref().unwrap();
        // SAFETY: the function takes no arguments.
        let default_method = || unsafe { (ui.UI_get_default_method)() };
        let before = default_method();
        assert!(load("wrong").is_err());
        assert_eq!(default_method(), before);
        let loaded = load("right").unwrap();
        assert_ne!(default_method(), before);
        assert!(evp_pkey_eq(&loaded, &key));
        drop(loaded);
        assert_eq!(default_method(), before);
    }

    #[test]
    fn engine() {
        if !available() {
            return;
        }
        let source = parse_openssl_key_source_argument("engine:there-is-no-such-engine").unwrap();
        assert!(openssl_load_private_key(&source, "key").is_err());
    }
}
