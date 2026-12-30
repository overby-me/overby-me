//! The structures of `libcryptsetup.h`.

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr::null;

use sd_luks::PbkdfType;

#[repr(C)]
pub struct CryptPbkdfType {
    pub kind: *const c_char,
    pub hash: *const c_char,
    pub time_ms: u32,
    pub iterations: u32,
    pub max_memory_kb: u32,
    pub parallel_threads: u32,
    pub flags: u32,
}

#[repr(C)]
pub struct CryptParamsPlain {
    pub hash: *const c_char,
    pub offset: u64,
    pub skip: u64,
    pub size: u64,
    pub sector_size: u32,
}

#[repr(C)]
pub struct CryptParamsLuks2 {
    pub pbkdf: *const CryptPbkdfType,
    pub integrity: *const c_char,
    pub integrity_params: *const CryptParamsIntegrity,
    pub data_alignment: usize,
    pub data_device: *const c_char,
    pub sector_size: u32,
    pub label: *const c_char,
    pub subsystem: *const c_char,
}

#[repr(C)]
pub struct CryptParamsIntegrity {
    pub journal_size: u64,
    pub journal_watermark: c_uint,
    pub journal_commit_time: c_uint,
    pub interleave_sectors: u32,
    pub tag_size: u32,
    pub sector_size: u32,
    pub buffer_sectors: u32,
    pub integrity: *const c_char,
    pub integrity_key_size: u32,
    pub journal_integrity: *const c_char,
    pub journal_integrity_key: *const c_char,
    pub journal_integrity_key_size: u32,
    pub journal_crypt: *const c_char,
    pub journal_crypt_key: *const c_char,
    pub journal_crypt_key_size: u32,
}

#[repr(C)]
pub struct CryptParamsVerity {
    pub hash_name: *const c_char,
    pub data_device: *const c_char,
    pub hash_device: *const c_char,
    pub fec_device: *const c_char,
    pub salt: *const c_char,
    pub salt_size: u32,
    pub hash_type: u32,
    pub data_block_size: u32,
    pub hash_block_size: u32,
    pub data_size: u64,
    pub hash_area_offset: u64,
    pub fec_area_offset: u64,
    pub fec_roots: u32,
    pub flags: u32,
}

#[repr(C)]
pub struct CryptParamsTcrypt {
    pub passphrase: *const c_char,
    pub passphrase_size: usize,
    pub keyfiles: *const *const c_char,
    pub keyfiles_count: c_uint,
    pub hash_name: *const c_char,
    pub cipher: *const c_char,
    pub mode: *const c_char,
    pub key_size: usize,
    pub flags: u32,
    pub veracrypt_pim: u32,
}

#[repr(C)]
pub struct CryptParamsReencrypt {
    pub mode: c_int,
    pub direction: c_int,
    pub resilience: *const c_char,
    pub hash: *const c_char,
    pub data_shift: u64,
    pub max_hotzone_size: u64,
    pub device_size: u64,
    pub luks2: *const CryptParamsLuks2,
    pub flags: u32,
}

#[repr(C)]
pub struct CryptActiveDevice {
    pub offset: u64,
    pub iv_offset: u64,
    pub size: u64,
    pub flags: u32,
}

#[repr(C)]
pub struct CryptTokenParamsLuks2Keyring {
    pub key_description: *const c_char,
}

pub type LogCallback = unsafe extern "C" fn(c_int, *const c_char, *mut c_void);
pub type ProgressCallback = unsafe extern "C" fn(u64, u64, *mut c_void) -> c_int;

pub fn string<'a>(s: *const c_char) -> Option<&'a str> {
    text(s).and_then(|s| s.to_str().ok())
}

pub fn text<'a>(s: *const c_char) -> Option<&'a CStr> {
    // SAFETY: callers pass what the C interface says is a string or NULL.
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) })
}

pub fn bytes<'a>(p: *const c_char, size: usize) -> &'a [u8] {
    if p.is_null() || size == 0 {
        return &[];
    }
    // SAFETY: callers pass a buffer and its size, as the C interface has them.
    unsafe { std::slice::from_raw_parts(p.cast(), size) }
}

impl CryptPbkdfType {
    pub fn get(&self) -> PbkdfType {
        PbkdfType {
            kind: text(self.kind).unwrap_or_default().to_owned(),
            hash: text(self.hash).unwrap_or_default().to_owned(),
            time_ms: self.time_ms,
            iterations: self.iterations,
            max_memory_kb: self.max_memory_kb,
            parallel_threads: self.parallel_threads,
            flags: self.flags,
        }
    }

    /// The strings are those of `p`, which has to stay where it is.
    pub fn of(p: &PbkdfType) -> Self {
        let string = |s: &CStr| if s.is_empty() { null() } else { s.as_ptr() };
        Self {
            kind: string(&p.kind),
            hash: string(&p.hash),
            time_ms: p.time_ms,
            iterations: p.iterations,
            max_memory_kb: p.max_memory_kb,
            parallel_threads: p.parallel_threads,
            flags: p.flags,
        }
    }
}
