//! What this crate needs of `p11-kit/pkcs11.h`, `p11-kit.h` and `uri.h`.

#![allow(non_camel_case_types, non_snake_case, clippy::upper_case_acronyms)]

use std::ffi::{c_char, c_int, c_uchar, c_ulong, c_void};

use sd_basic::dlsym_table;

pub type CK_RV = c_ulong;
pub type CK_ULONG = c_ulong;
pub type CK_SLOT_ID = c_ulong;
pub type CK_SESSION_HANDLE = c_ulong;
pub type CK_OBJECT_HANDLE = c_ulong;
pub type CK_OBJECT_CLASS = c_ulong;

pub const CKR_OK: CK_RV = 0;
pub const CKR_HOST_MEMORY: CK_RV = 2;
pub const CKR_ATTRIBUTE_TYPE_INVALID: CK_RV = 0x12;
pub const CKR_PIN_INCORRECT: CK_RV = 0xa0;
pub const CKR_PIN_LEN_RANGE: CK_RV = 0xa2;
pub const CKR_PIN_LOCKED: CK_RV = 0xa4;
pub const CKR_TOKEN_NOT_PRESENT: CK_RV = 0xe0;
pub const CKR_BUFFER_TOO_SMALL: CK_RV = 0x150;

pub const CK_UNAVAILABLE_INFORMATION: CK_ULONG = CK_ULONG::MAX;

/// Of slots
pub const CKF_TOKEN_PRESENT: CK_ULONG = 1 << 0;
pub const CKF_HW_SLOT: CK_ULONG = 1 << 2;
/// Of tokens
pub const CKF_LOGIN_REQUIRED: CK_ULONG = 1 << 2;
pub const CKF_PROTECTED_AUTHENTICATION_PATH: CK_ULONG = 1 << 8;
pub const CKF_USER_PIN_COUNT_LOW: CK_ULONG = 1 << 16;
pub const CKF_USER_PIN_FINAL_TRY: CK_ULONG = 1 << 17;
/// Of sessions
pub const CKF_SERIAL_SESSION: CK_ULONG = 1 << 2;
/// Of mechanisms
pub const CKF_EC_UNCOMPRESS: CK_ULONG = 1 << 24;
pub const CKF_EC_COMPRESS: CK_ULONG = 1 << 25;

pub const CKU_USER: CK_ULONG = 1;

pub const CKA_CLASS: CK_ULONG = 0;
pub const CKA_TOKEN: CK_ULONG = 1;
pub const CKA_LABEL: CK_ULONG = 3;
pub const CKA_VALUE: CK_ULONG = 0x11;
pub const CKA_CERTIFICATE_TYPE: CK_ULONG = 0x80;
pub const CKA_KEY_TYPE: CK_ULONG = 0x100;
pub const CKA_ID: CK_ULONG = 0x102;
pub const CKA_SENSITIVE: CK_ULONG = 0x103;
pub const CKA_DECRYPT: CK_ULONG = 0x105;
pub const CKA_DERIVE: CK_ULONG = 0x10c;
pub const CKA_MODULUS: CK_ULONG = 0x120;
pub const CKA_PUBLIC_EXPONENT: CK_ULONG = 0x122;
pub const CKA_PUBLIC_KEY_INFO: CK_ULONG = 0x129;
pub const CKA_EXTRACTABLE: CK_ULONG = 0x162;
pub const CKA_EC_PARAMS: CK_ULONG = 0x180;
pub const CKA_EC_POINT: CK_ULONG = 0x181;

pub const CKO_CERTIFICATE: CK_OBJECT_CLASS = 1;
pub const CKO_PUBLIC_KEY: CK_OBJECT_CLASS = 2;
pub const CKO_PRIVATE_KEY: CK_OBJECT_CLASS = 3;
pub const CKO_SECRET_KEY: CK_OBJECT_CLASS = 4;

pub const CKC_X_509: CK_ULONG = 0;

pub const CKK_RSA: CK_ULONG = 0;
pub const CKK_EC: CK_ULONG = 3;
pub const CKK_GENERIC_SECRET: CK_ULONG = 0x10;

pub const CKM_RSA_PKCS: CK_ULONG = 1;
pub const CKM_RSA_PKCS_OAEP: CK_ULONG = 9;
pub const CKM_SHA_1: CK_ULONG = 0x220;
pub const CKM_SHA256: CK_ULONG = 0x250;
pub const CKM_ECDH1_DERIVE: CK_ULONG = 0x1050;

pub const CKG_MGF1_SHA1: CK_ULONG = 1;
pub const CKG_MGF1_SHA256: CK_ULONG = 2;
pub const CKZ_DATA_SPECIFIED: CK_ULONG = 1;
pub const CKD_NULL: CK_ULONG = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CK_VERSION {
    pub major: c_uchar,
    pub minor: c_uchar,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CK_INFO {
    pub cryptokiVersion: CK_VERSION,
    pub manufacturerID: [c_uchar; 32],
    pub flags: CK_ULONG,
    pub libraryDescription: [c_uchar; 32],
    pub libraryVersion: CK_VERSION,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CK_SLOT_INFO {
    pub slotDescription: [c_uchar; 64],
    pub manufacturerID: [c_uchar; 32],
    pub flags: CK_ULONG,
    pub hardwareVersion: CK_VERSION,
    pub firmwareVersion: CK_VERSION,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CK_TOKEN_INFO {
    pub label: [c_uchar; 32],
    pub manufacturerID: [c_uchar; 32],
    pub model: [c_uchar; 16],
    pub serialNumber: [c_uchar; 16],
    pub flags: CK_ULONG,
    pub ulMaxSessionCount: CK_ULONG,
    pub ulSessionCount: CK_ULONG,
    pub ulMaxRwSessionCount: CK_ULONG,
    pub ulRwSessionCount: CK_ULONG,
    pub ulMaxPinLen: CK_ULONG,
    pub ulMinPinLen: CK_ULONG,
    pub ulTotalPublicMemory: CK_ULONG,
    pub ulFreePublicMemory: CK_ULONG,
    pub ulTotalPrivateMemory: CK_ULONG,
    pub ulFreePrivateMemory: CK_ULONG,
    pub hardwareVersion: CK_VERSION,
    pub firmwareVersion: CK_VERSION,
    pub utcTime: [c_uchar; 16],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CK_SESSION_INFO {
    pub slotID: CK_SLOT_ID,
    pub state: CK_ULONG,
    pub flags: CK_ULONG,
    pub ulDeviceError: CK_ULONG,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CK_ATTRIBUTE {
    pub kind: CK_ULONG,
    pub pValue: *mut c_void,
    pub ulValueLen: CK_ULONG,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CK_MECHANISM {
    pub mechanism: CK_ULONG,
    pub pParameter: *mut c_void,
    pub ulParameterLen: CK_ULONG,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CK_MECHANISM_INFO {
    pub ulMinKeySize: CK_ULONG,
    pub ulMaxKeySize: CK_ULONG,
    pub flags: CK_ULONG,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CK_RSA_PKCS_OAEP_PARAMS {
    pub hashAlg: CK_ULONG,
    pub mgf: CK_ULONG,
    pub source: CK_ULONG,
    pub pSourceData: *mut c_void,
    pub ulSourceDataLen: CK_ULONG,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CK_ECDH1_DERIVE_PARAMS {
    pub kdf: CK_ULONG,
    pub ulSharedDataLen: CK_ULONG,
    pub pSharedData: *mut c_uchar,
    pub ulPublicDataLen: CK_ULONG,
    pub pPublicData: *mut c_uchar,
}

type Unused = *const c_void;

type Session = unsafe extern "C" fn(CK_SESSION_HANDLE) -> CK_RV;
type GetSlotInfo<T> = unsafe extern "C" fn(CK_SLOT_ID, *mut T) -> CK_RV;
type Attributes =
    unsafe extern "C" fn(CK_SESSION_HANDLE, CK_OBJECT_HANDLE, *mut CK_ATTRIBUTE, CK_ULONG) -> CK_RV;

/// p11-kit makes sure that there is a function in every place.
#[repr(C)]
pub struct CK_FUNCTION_LIST {
    version: CK_VERSION,
    C_Initialize: Unused,
    C_Finalize: Unused,
    pub C_GetInfo: unsafe extern "C" fn(*mut CK_INFO) -> CK_RV,
    C_GetFunctionList: Unused,
    pub C_GetSlotList: unsafe extern "C" fn(c_uchar, *mut CK_SLOT_ID, *mut CK_ULONG) -> CK_RV,
    pub C_GetSlotInfo: GetSlotInfo<CK_SLOT_INFO>,
    pub C_GetTokenInfo: GetSlotInfo<CK_TOKEN_INFO>,
    C_GetMechanismList: Unused,
    pub C_GetMechanismInfo:
        unsafe extern "C" fn(CK_SLOT_ID, CK_ULONG, *mut CK_MECHANISM_INFO) -> CK_RV,
    C_InitToken: Unused,
    C_InitPIN: Unused,
    C_SetPIN: Unused,
    pub C_OpenSession: unsafe extern "C" fn(
        CK_SLOT_ID,
        CK_ULONG,
        *mut c_void,
        *const c_void,
        *mut CK_SESSION_HANDLE,
    ) -> CK_RV,
    pub C_CloseSession: Session,
    C_CloseAllSessions: Unused,
    pub C_GetSessionInfo: unsafe extern "C" fn(CK_SESSION_HANDLE, *mut CK_SESSION_INFO) -> CK_RV,
    C_GetOperationState: Unused,
    C_SetOperationState: Unused,
    pub C_Login: unsafe extern "C" fn(CK_SESSION_HANDLE, CK_ULONG, *mut c_uchar, CK_ULONG) -> CK_RV,
    C_Logout: Unused,
    C_CreateObject: Unused,
    C_CopyObject: Unused,
    pub C_DestroyObject: unsafe extern "C" fn(CK_SESSION_HANDLE, CK_OBJECT_HANDLE) -> CK_RV,
    C_GetObjectSize: Unused,
    pub C_GetAttributeValue: Attributes,
    C_SetAttributeValue: Unused,
    pub C_FindObjectsInit:
        unsafe extern "C" fn(CK_SESSION_HANDLE, *mut CK_ATTRIBUTE, CK_ULONG) -> CK_RV,
    pub C_FindObjects: unsafe extern "C" fn(
        CK_SESSION_HANDLE,
        *mut CK_OBJECT_HANDLE,
        CK_ULONG,
        *mut CK_ULONG,
    ) -> CK_RV,
    pub C_FindObjectsFinal: Session,
    C_EncryptInit: Unused,
    C_Encrypt: Unused,
    C_EncryptUpdate: Unused,
    C_EncryptFinal: Unused,
    pub C_DecryptInit:
        unsafe extern "C" fn(CK_SESSION_HANDLE, *mut CK_MECHANISM, CK_OBJECT_HANDLE) -> CK_RV,
    pub C_Decrypt: unsafe extern "C" fn(
        CK_SESSION_HANDLE,
        *mut c_uchar,
        CK_ULONG,
        *mut c_uchar,
        *mut CK_ULONG,
    ) -> CK_RV,
    C_DecryptUpdate: Unused,
    C_DecryptFinal: Unused,
    C_DigestInit: Unused,
    C_Digest: Unused,
    C_DigestUpdate: Unused,
    C_DigestKey: Unused,
    C_DigestFinal: Unused,
    C_SignInit: Unused,
    C_Sign: Unused,
    C_SignUpdate: Unused,
    C_SignFinal: Unused,
    C_SignRecoverInit: Unused,
    C_SignRecover: Unused,
    C_VerifyInit: Unused,
    C_Verify: Unused,
    C_VerifyUpdate: Unused,
    C_VerifyFinal: Unused,
    C_VerifyRecoverInit: Unused,
    C_VerifyRecover: Unused,
    C_DigestEncryptUpdate: Unused,
    C_DecryptDigestUpdate: Unused,
    C_SignEncryptUpdate: Unused,
    C_DecryptVerifyUpdate: Unused,
    C_GenerateKey: Unused,
    C_GenerateKeyPair: Unused,
    C_WrapKey: Unused,
    C_UnwrapKey: Unused,
    pub C_DeriveKey: unsafe extern "C" fn(
        CK_SESSION_HANDLE,
        *mut CK_MECHANISM,
        CK_OBJECT_HANDLE,
        *mut CK_ATTRIBUTE,
        CK_ULONG,
        *mut CK_OBJECT_HANDLE,
    ) -> CK_RV,
    C_SeedRandom: Unused,
    pub C_GenerateRandom: unsafe extern "C" fn(CK_SESSION_HANDLE, *mut c_uchar, CK_ULONG) -> CK_RV,
    C_GetFunctionStatus: Unused,
    C_CancelFunction: Unused,
    C_WaitForSlotEvent: Unused,
}

pub enum P11KitUri {}

pub const P11_KIT_URI_OK: c_int = 0;
pub const P11_KIT_URI_FOR_ANY: c_int = 0xffff;

type Functions = *mut CK_FUNCTION_LIST;

dlsym_table! {
    pub struct P11Kit("libp11-kit.so.0") {
        p11_kit_module_get_name: fn(Functions) -> *mut c_char,
        p11_kit_modules_finalize_and_release: fn(*mut Functions),
        p11_kit_modules_load_and_initialize: fn(c_int) -> *mut Functions,
        p11_kit_strerror: fn(CK_RV) -> *const c_char,
        p11_kit_uri_format: fn(*mut P11KitUri, c_int, *mut *mut c_char) -> c_int,
        p11_kit_uri_free: fn(*mut P11KitUri),
        p11_kit_uri_get_attributes: fn(*mut P11KitUri, *mut CK_ULONG) -> *mut CK_ATTRIBUTE,
        p11_kit_uri_get_attribute: fn(*mut P11KitUri, CK_ULONG) -> *mut CK_ATTRIBUTE,
        p11_kit_uri_set_attribute: fn(*mut P11KitUri, *mut CK_ATTRIBUTE) -> c_int,
        p11_kit_uri_get_module_info: fn(*mut P11KitUri) -> *mut CK_INFO,
        p11_kit_uri_get_slot_info: fn(*mut P11KitUri) -> *mut CK_SLOT_INFO,
        p11_kit_uri_get_token_info: fn(*mut P11KitUri) -> *mut CK_TOKEN_INFO,
        p11_kit_uri_match_token_info: fn(*const P11KitUri, *const CK_TOKEN_INFO) -> c_int,
        p11_kit_uri_message: fn(c_int) -> *const c_char,
        p11_kit_uri_new: fn() -> *mut P11KitUri,
        p11_kit_uri_parse: fn(*const c_char, c_int, *mut P11KitUri) -> c_int,
    }
}
