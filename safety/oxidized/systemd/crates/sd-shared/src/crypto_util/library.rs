//! The functions of `src/shared/crypto-util.c` as upstream has them, with libcrypto loaded at run time.

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void};
use std::fmt;
use std::marker::PhantomData;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::ptr::{null, null_mut};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use nix::fcntl::AT_FDCWD;
use sd_basic::ask_password_api::{AskPasswordFlags, AskPasswordRequest, ask_password_auto};
use sd_basic::dlfcn_util::{Library, load_once};
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::hexdecoct::hexmem;
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::memory_util::Erased;
use sd_basic::random_util::crypto_random_bytes;
use sd_basic::sha256::sha256_direct;
use sd_basic::time::Usec;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno, log_full,
    log_full_errno_field,
};

use super::{
    Argon2IdParameters, CertificateSource, CertificateSourceType, EVP_PKEY_EC, EVP_PKEY_RSA,
    KeySource, KeySourceType, RsaPadding, X509_FINGERPRINT_SIZE,
};
use crate::log_error_synthetic;

const NID_UNDEF: c_int = 0;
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
    OPENSSL_STACK: OPENSSL_sk_free,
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

#[allow(non_camel_case_types, clippy::upper_case_acronyms)]
enum GENERAL_NAMES {}
#[allow(non_camel_case_types, clippy::upper_case_acronyms)]
enum X509_ALGOR {}
#[allow(non_camel_case_types, clippy::upper_case_acronyms)]
enum X509_PUBKEY {}
#[allow(non_camel_case_types, clippy::upper_case_acronyms)]
enum X509_STORE {}
#[allow(non_camel_case_types, clippy::upper_case_acronyms)]
enum X509_STORE_CTX {}
#[allow(non_camel_case_types, clippy::upper_case_acronyms)]
enum X509_VERIFY_PARAM {}

// What chain.rs calls. An ASN1_STRING and an entry of a name are declared as c_void.
symbol_table! {
    struct ChainFunctions {
        ASN1_STRING_get0_data: unsafe extern "C" fn(*const c_void) -> *const c_uchar,
        ASN1_STRING_length: unsafe extern "C" fn(*const c_void) -> c_int,
        ASN1_STRING_to_UTF8: unsafe extern "C" fn(*mut *mut c_uchar, *const c_void) -> c_int,
        EVP_PKEY_get_security_bits: unsafe extern "C" fn(*const EVP_PKEY) -> c_int,
        GENERAL_NAMES_free: unsafe extern "C" fn(*mut GENERAL_NAMES),
        GENERAL_NAME_get0_value: unsafe extern "C" fn(*const c_void, *mut c_int) -> *const c_void,
        OPENSSL_sk_num: unsafe extern "C" fn(*const c_void) -> c_int,
        OPENSSL_sk_value: unsafe extern "C" fn(*const c_void, c_int) -> *const c_void,
        PEM_read_bio_X509_AUX: ReadPem<X509_st>,
        X509_NAME_ENTRY_get_data: unsafe extern "C" fn(*const c_void) -> *const c_void,
        X509_NAME_get_entry: unsafe extern "C" fn(*const X509_NAME, c_int) -> *const c_void,
        X509_NAME_get_index_by_NID: unsafe extern "C" fn(*const X509_NAME, c_int, c_int) -> c_int,
        X509_PUBKEY_get0_param: unsafe extern "C" fn(
            *mut *mut c_void, *mut *const c_uchar, *mut c_int, *mut *const X509_ALGOR, *const X509_PUBKEY) -> c_int,
        X509_STORE_CTX_free: unsafe extern "C" fn(*mut X509_STORE_CTX),
        X509_STORE_CTX_get0_param: unsafe extern "C" fn(*const X509_STORE_CTX) -> *mut X509_VERIFY_PARAM,
        X509_STORE_CTX_get_error: unsafe extern "C" fn(*const X509_STORE_CTX) -> c_int,
        X509_STORE_CTX_init: unsafe extern "C" fn(
            *mut X509_STORE_CTX, *mut X509_STORE, *mut X509_st, *mut OPENSSL_STACK) -> c_int,
        X509_STORE_CTX_new: unsafe extern "C" fn() -> *mut X509_STORE_CTX,
        X509_STORE_CTX_set_default: unsafe extern "C" fn(*mut X509_STORE_CTX, *const c_char) -> c_int,
        X509_STORE_add_cert: unsafe extern "C" fn(*mut X509_STORE, *mut X509_st) -> c_int,
        X509_STORE_free: unsafe extern "C" fn(*mut X509_STORE),
        X509_STORE_new: unsafe extern "C" fn() -> *mut X509_STORE,
        X509_VERIFY_PARAM_set_auth_level: unsafe extern "C" fn(*mut X509_VERIFY_PARAM, c_int),
        X509_VERIFY_PARAM_set_depth: unsafe extern "C" fn(*mut X509_VERIFY_PARAM, c_int),
        X509_VERIFY_PARAM_set_flags: unsafe extern "C" fn(*mut X509_VERIFY_PARAM, c_ulong) -> c_int,
        X509_VERIFY_PARAM_set_hostflags: unsafe extern "C" fn(*mut X509_VERIFY_PARAM, c_uint),
        X509_VERIFY_PARAM_set_time: unsafe extern "C" fn(*mut X509_VERIFY_PARAM, libc::time_t),
        X509_check_host: unsafe extern "C" fn(
            *mut X509_st, *const c_char, usize, c_uint, *mut *mut c_char) -> c_int,
        X509_check_ip: unsafe extern "C" fn(*mut X509_st, *const c_uchar, usize, c_uint) -> c_int,
        X509_get_X509_PUBKEY: unsafe extern "C" fn(*const X509_st) -> *const X509_PUBKEY,
        X509_get_ext_d2i: unsafe extern "C" fn(
            *const X509_st, c_int, *mut c_int, *mut c_int) -> *mut GENERAL_NAMES,
        X509_get_extension_flags: unsafe extern "C" fn(*mut X509_st) -> u32,
        X509_get_key_usage: unsafe extern "C" fn(*mut X509_st) -> u32,
        X509_get_signature_info: unsafe extern "C" fn(
            *mut X509_st, *mut c_int, *mut c_int, *mut c_int, *mut u32) -> c_int,
        X509_verify_cert: unsafe extern "C" fn(*mut X509_STORE_CTX) -> c_int,
        X509_verify_cert_error_string: unsafe extern "C" fn(c_long) -> *const c_char,
        i2d_X509_ALGOR: ToDer<X509_ALGOR>,
        i2d_X509_NAME: ToDer<X509_NAME>,
        i2d_X509_PUBKEY: ToDer<X509_PUBKEY>,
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
        EVP_PKEY_CTX_set_rsa_keygen_bits: unsafe extern "C" fn(*mut EVP_PKEY_CTX, c_int) -> c_int,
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
        OPENSSL_sk_free: unsafe extern "C" fn(*mut OPENSSL_STACK),
        OPENSSL_sk_new_null: unsafe extern "C" fn() -> *mut OPENSSL_STACK,
        OPENSSL_sk_push: unsafe extern "C" fn(*mut OPENSSL_STACK, *const c_void) -> c_int,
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
        PKCS7_verify: unsafe extern "C" fn(
            *mut PKCS7, *mut OPENSSL_STACK, *mut c_void, *mut BIO, *mut BIO, c_int) -> c_int,
        PKCS5_PBKDF2_HMAC: unsafe extern "C" fn(
            *const c_char, c_int, *const c_uchar, c_int, c_int, *const EVP_MD, c_int, *mut c_uchar) -> c_int,
        X509_NAME_oneline: unsafe extern "C" fn(*const X509_NAME, *mut c_char, c_int) -> *mut c_char,
        X509_free: unsafe extern "C" fn(*mut X509_st),
        X509_get_pubkey: unsafe extern "C" fn(*mut X509_st) -> *mut EVP_PKEY,
        X509_verify: unsafe extern "C" fn(*mut X509_st, *mut EVP_PKEY) -> c_int,
        X509_get_subject_name: unsafe extern "C" fn(*const X509_st) -> *const X509_NAME,
        d2i_ECPKParameters: unsafe extern "C" fn(
            *mut *mut EC_GROUP, *mut *const c_uchar, c_long) -> *mut EC_GROUP,
        d2i_PKCS7: unsafe extern "C" fn(*mut *mut PKCS7, *mut *const c_uchar, c_long) -> *mut PKCS7,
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
        // Whoever needs them fails without them, and nobody else.
        chain: ChainFunctions,
        // Not in OpenSSL 4
        engine: EngineFunctions,
        // Not in a libcrypto that was built without it
        ui: UiFunctions,
    }
}

#[path = "chain.rs"]
pub mod chain;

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

    /// A new private key with the public exponent 65537.
    pub fn generate_rsa(bits: u16) -> Result<Self> {
        let lib = libcrypto(LOG_DEBUG)?;
        // SAFETY: the function takes any number, and NULL stands for no engine.
        let p = unsafe { (lib.EVP_PKEY_CTX_new_id)(EVP_PKEY_RSA, null_mut()) };
        let ctx = lib.own(p, "Failed to allocate RSA key generation context")?;
        // SAFETY: the context is valid.
        let r = unsafe { (lib.EVP_PKEY_keygen_init)(ctx.p) };
        lib.check(r > 0, "Failed to initialize RSA key generation context")?;
        // SAFETY: the context is one for generating RSA keys.
        let r = unsafe { (lib.EVP_PKEY_CTX_set_rsa_keygen_bits)(ctx.p, bits.into()) };
        lib.check(r > 0, "Failed to set the size of the RSA key")?;
        let mut pkey = null_mut();
        // SAFETY: the context is valid, and NULL has the library make a new key.
        let r = unsafe { (lib.EVP_PKEY_keygen)(ctx.p, &raw mut pkey) };
        lib.check(r > 0, "Failed to generate RSA key pair")?;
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

/// Sets the size of the library's thread pool, and restores it when dropped. The pool is that of the process: if another thread
/// took it away meanwhile, the library would wait for a thread forever.
struct MaxThreads(
    &'static LibCrypto,
    u64,
    #[allow(dead_code)] MutexGuard<'static, ()>,
);

impl MaxThreads {
    fn set(lib: &'static LibCrypto, n: u32) -> Result<Option<Self>> {
        let Some(set) = lib.OSSL_set_max_threads.filter(|_| n > 1) else {
            return Ok(None);
        };
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        // SAFETY: NULL is the default context.
        let saved = lib
            .OSSL_get_max_threads
            .map_or(0, |get| unsafe { get(null_mut()) });
        // SAFETY: as above.
        let r = unsafe { set(null_mut(), n.into()) };
        lib.check(r != 0, "Failed to set Argon2id thread pool size")?;
        Ok(Some(Self(lib, saved, lock)))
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

/// Whether one of these certificates, given as (name, PEM), made the detached signature of the data. Neither the
/// validity of the certificates is checked nor who issued them. `EINVAL` if the signature is not one in DER.
pub fn pkcs7_verify_detached(
    signature: &[u8],
    data: &[u8],
    certificates: &[(String, Vec<u8>)],
) -> Result<bool> {
    const PKCS7_NOINTERN: c_int = 0x10;
    const PKCS7_NOVERIFY: c_int = 0x20;

    let lib = libcrypto(LOG_DEBUG)?;
    let mut t = signature.as_ptr();
    let size = c_long::try_from(signature.len()).map_err(|_e| Errno::EFBIG)?;
    // SAFETY: the pointer moves within the buffer, whose size it is.
    let p7 = unsafe { (lib.d2i_PKCS7)(null_mut(), &raw mut t, size) };
    let p7 = lib
        .own(p7, "Failed to parse PKCS7 DER signature data")
        .map_err(|_e| Errno::EINVAL)?;

    let mut certs = Vec::new();
    for (name, pem) in certificates {
        match lib.own(
            read_pem(lib, pem, lib.PEM_read_bio_X509)?,
            "Failed to parse PEM",
        ) {
            Ok(c) => certs.push(c),
            Err(_logged) => log_debug!("Failed to load X509 certificate '{name}', ignoring."),
        }
    }
    // SAFETY: the function takes no arguments.
    let sk = lib.own(
        unsafe { (lib.OPENSSL_sk_new_null)() },
        "Failed to create stack",
    )?;
    for c in &certs {
        // SAFETY: the stack only refers to the certificate, does not own it, and is dropped before it.
        if unsafe { (lib.OPENSSL_sk_push)(sk.p, c.p.cast()) } == 0 {
            return Err(Errno::ENOMEM);
        }
    }
    let flags = PKCS7_NOINTERN | PKCS7_NOVERIFY;
    // SAFETY: all objects are valid. The output is not wanted, and neither is a list of who is trusted.
    let r = with_mem_bio(lib, data, |bio| unsafe {
        (lib.PKCS7_verify)(p7.p, sk.p, null_mut(), bio, null_mut(), flags)
    })?;
    if r != 1 {
        log_openssl_errors(
            lib,
            LOG_DEBUG,
            format_args!("Userspace PKCS#7 validation failed"),
        );
        return Ok(false);
    }
    log_debug!("Userspace PKCS#7 validation succeeded.");
    Ok(true)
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
#[path = "../tests/crypto_util_library.rs"]
pub mod tests;

#[cfg(test)]
#[allow(
    clippy::duplicate_mod,
    reason = "the other way has to pass the same tests"
)]
#[path = "../tests/crypto_util.rs"]
mod interface_tests;
