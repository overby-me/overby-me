//! Certificates of the other side of a connection: whether a chain of them leads to one that is trusted, and for which host the first is.
//! `X509_verify_cert()` decides, with the settings of whoever asks, and nothing here has an opinion of its own.

use std::ffi::{CStr, c_int, c_uint, c_ulong};
use std::fmt;
use std::net::IpAddr;
use std::ptr::{null, null_mut};

use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result};

use super::{
    ChainFunctions, GENERAL_NAMES, LibCrypto, OPENSSL_STACK, Object, Owned, X509, X509_NAME,
    X509_STORE, X509_STORE_CTX, int_len, libcrypto, with_mem_bio, x509_get_pubkey,
};

const X509_V_FLAG_TRUSTED_FIRST: c_ulong = 0x8000;
const X509_V_FLAG_PARTIAL_CHAIN: c_ulong = 0x80000;
const X509_V_ERR_UNSPECIFIED: c_int = 1;
const X509_CHECK_FLAG_ALWAYS_CHECK_SUBJECT: c_uint = 0x1;
const X509_CHECK_FLAG_NO_PARTIAL_WILDCARDS: c_uint = 0x4;
const NID_COMMON_NAME: c_int = 13;
const NID_SUBJECT_ALT_NAME: c_int = 85;
const GEN_DNS: c_int = 2;
const GEN_IPADD: c_int = 7;
const KU_DIGITAL_SIGNATURE: u32 = 0x80;

macro_rules! freed_by {
    ($($name:ident: $free:ident),+) => { $(
        impl Object for $name {
            unsafe fn free(lib: &LibCrypto, p: *mut Self) {
                if let Some(c) = &lib.chain {
                    // SAFETY: the function is the one for this type.
                    unsafe { (c.$free)(p) };
                }
            }
        }
    )+ };
}
freed_by! {
    GENERAL_NAMES: GENERAL_NAMES_free,
    X509_STORE: X509_STORE_free,
    X509_STORE_CTX: X509_STORE_CTX_free
}

fn functions() -> Result<(&'static LibCrypto, &'static ChainFunctions)> {
    let lib = libcrypto(LOG_DEBUG)?;
    Ok((lib, lib.chain.as_ref().ok_or(Errno::EOPNOTSUPP)?))
}

/// `EOPNOTSUPP` if there is no libcrypto, or none that can judge a chain.
pub fn dlopen_libcrypto_for_chains() -> Result {
    functions().map(drop)
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// The name that libssl gives to its defaults: "ssl_server" for a client, which has the purpose and the kind of trust. `None` for any.
    pub defaults: Option<&'static CStr>,
    /// `SSL_CTX_set_security_level()`: how strong keys and signatures have to be
    pub security_level: i32,
    /// How many certificates may be between the first one and the one that is trusted
    pub depth: Option<i32>,
    /// Whether any certificate that is trusted ends the chain, and not only one that has signed itself
    pub partial_chain: bool,
    /// Whether the caller takes the common name for that of a host. Constraints for such names have to be about it as well then, which OpenSSL 4
    /// does not know by itself.
    pub common_name: bool,
    /// In seconds since the epoch
    pub now: i64,
}

/// Why there is no good chain: `X509_STORE_CTX_get_error()`, and what the library says about that
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainError {
    pub code: i32,
    pub text: String,
}

pub struct Store {
    store: Owned<X509_STORE>,
    subjects: Vec<Vec<u8>>,
}

// SAFETY: a store has a lock of its own, and may be asked by several threads at once. Only `&mut self` adds to it.
unsafe impl Send for Store {}
// SAFETY: as above.
unsafe impl Sync for Store {}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Store({} certificates)", self.subjects.len())
    }
}

impl Store {
    pub fn new() -> Result<Self> {
        let (lib, c) = functions()?;
        // SAFETY: the function takes no arguments.
        let store = lib.own(
            unsafe { (c.X509_STORE_new)() },
            "Failed to create certificate store",
        )?;
        Ok(Self {
            store,
            subjects: Vec::new(),
        })
    }

    /// Adds the certificates in PEM format. As for `X509_load_cert_crl_file()` and GnuTLS one that cannot be read spoils all. With `notes` also
    /// those that say whom to trust for what (`BEGIN TRUSTED CERTIFICATE`), which only OpenSSL knows.
    pub fn add_pem(&mut self, pem: &[u8], notes: bool) -> Result {
        let (lib, c) = functions()?;
        let read = if notes {
            c.PEM_read_bio_X509_AUX
        } else {
            lib.PEM_read_bio_X509
        };
        let certificates = with_mem_bio(lib, pem, |bio| {
            let mut all = Vec::new();
            loop {
                // SAFETY: the BIO is valid, and certificates have no password that somebody would be asked for.
                let p = unsafe { read(bio, null_mut(), null(), null_mut()) };
                if !p.is_null() {
                    all.push(X509(Owned { p, lib }));
                } else if lib.is_at_end_of_pem() {
                    break Ok(all);
                } else {
                    break Err(Errno::EBADMSG);
                }
            }
        })??;
        for certificate in certificates {
            // SAFETY: both are valid. The store takes a reference of its own, and does not mind one that it has.
            let r = unsafe { (c.X509_STORE_add_cert)(self.store.p, certificate.0.p) };
            lib.check(r == 1, "Failed to trust a certificate")?;
            self.subjects.push(certificate.subject_name()?);
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.subjects.is_empty()
    }

    /// In DER
    pub fn subjects(&self) -> &[Vec<u8>] {
        &self.subjects
    }

    /// Whether the first certificate of the chain leads to one of the store, as libssl asks for it. The others can be in any order.
    pub fn verify(&self, chain: &[&X509], s: &Settings) -> std::result::Result<(), ChainError> {
        let failed = |_e| chain_error(X509_V_ERR_UNSPECIFIED);
        let (lib, c) = functions().map_err(failed)?;
        let first = chain
            .first()
            .ok_or_else(|| chain_error(X509_V_ERR_UNSPECIFIED))?;
        let stack = stack_of(lib, chain).map_err(failed)?;
        // SAFETY: the function takes no arguments.
        let ctx = lib
            .own(
                unsafe { (c.X509_STORE_CTX_new)() },
                "Failed to create context",
            )
            .map_err(failed)?;
        // SAFETY: all of them live longer than the context.
        let r = unsafe { (c.X509_STORE_CTX_init)(ctx.p, self.store.p, first.0.p, stack.p) };
        lib.check(r == 1, "Failed to set up verification")
            .map_err(failed)?;
        // SAFETY: the context is valid, and has parameters from the beginning.
        let param = unsafe { (c.X509_STORE_CTX_get0_param)(ctx.p) };
        // SAFETY: the parameters are valid.
        unsafe { (c.X509_VERIFY_PARAM_set_auth_level)(param, s.security_level) };
        if let Some(name) = s.defaults {
            // SAFETY: the context is valid, and the name is a string.
            let r = unsafe { (c.X509_STORE_CTX_set_default)(ctx.p, name.as_ptr()) };
            lib.check(r == 1, "Failed to set purpose").map_err(failed)?;
        }
        let mut flags = X509_V_FLAG_TRUSTED_FIRST;
        if s.partial_chain {
            flags |= X509_V_FLAG_PARTIAL_CHAIN;
        }
        // SAFETY: the parameters are valid.
        let r = unsafe { (c.X509_VERIFY_PARAM_set_flags)(param, flags) };
        lib.check(r == 1, "Failed to set flags").map_err(failed)?;
        if s.common_name {
            let flags = X509_CHECK_FLAG_ALWAYS_CHECK_SUBJECT | X509_CHECK_FLAG_NO_PARTIAL_WILDCARDS;
            // SAFETY: the parameters are valid.
            unsafe { (c.X509_VERIFY_PARAM_set_hostflags)(param, flags) };
        }
        if let Some(depth) = s.depth {
            // SAFETY: the parameters are valid.
            unsafe { (c.X509_VERIFY_PARAM_set_depth)(param, depth) };
        }
        // SAFETY: the parameters are valid.
        unsafe { (c.X509_VERIFY_PARAM_set_time)(param, s.now) };

        // SAFETY: the context is valid.
        let r = unsafe { (c.X509_verify_cert)(ctx.p) };
        // SAFETY: as above.
        let error = unsafe { (c.X509_STORE_CTX_get_error)(ctx.p) };
        lib.clear_errors();
        // 0 is a no, less is a failure. Both leave a number behind, but only the 1 is a yes.
        match (r, error) {
            (1, 0) => Ok(()),
            (_, 0) => Err(chain_error(X509_V_ERR_UNSPECIFIED)),
            (_, error) => Err(chain_error(error)),
        }
    }
}

pub fn chain_error(code: i32) -> ChainError {
    let text = functions().map_or_else(
        |_e| "libcrypto cannot be loaded".into(),
        |(_, c)| {
            // SAFETY: the function takes any number.
            let text = unsafe { (c.X509_verify_cert_error_string)(code.into()) };
            // SAFETY: it returns a constant string.
            let text = unsafe { CStr::from_ptr(text) };
            text.to_string_lossy().into_owned()
        },
    );
    ChainError { code, text }
}

/// Refers to the certificates, which have to outlive it.
fn stack_of(lib: &'static LibCrypto, certificates: &[&X509]) -> Result<Owned<OPENSSL_STACK>> {
    // SAFETY: the function takes no arguments.
    let stack = lib.own(
        unsafe { (lib.OPENSSL_sk_new_null)() },
        "Failed to create stack",
    )?;
    for c in certificates {
        // SAFETY: the stack only refers to the certificate, and does not own it.
        if unsafe { (lib.OPENSSL_sk_push)(stack.p, c.0.p.cast()) } == 0 {
            return Err(Errno::ENOMEM);
        }
    }
    Ok(stack)
}

/// A name in the extension `subjectAltName`
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AlternativeName {
    Dns(Vec<u8>),
    /// 4 or 16 bytes, if it makes sense
    Ip(Vec<u8>),
}

/// The key of a certificate, as it is written there, whether it makes sense or not
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateKey {
    /// All of it in DER (SubjectPublicKeyInfo)
    pub info: Vec<u8>,
    /// The contents of the AlgorithmIdentifier
    pub algorithm: Vec<u8>,
    pub bits: Vec<u8>,
}

/// The value inside one in DER, with a tag of one byte. The library has just written it, so it is well-formed.
fn contents(der: &[u8]) -> &[u8] {
    let header = match der.get(1) {
        Some(n) if *n >= 0x80 => 2 + usize::from(n & 0x7f),
        _ => 2,
    };
    der.get(header..).unwrap_or_default()
}

impl X509 {
    /// A certificate in DER without anything behind it. libssl refuses it as well if there is more.
    pub fn from_peer(der: &[u8]) -> Result<Self> {
        let lib = libcrypto(LOG_DEBUG)?;
        let mut t = der.as_ptr();
        // SAFETY: the pointer moves within the buffer, whose size it is.
        let p = unsafe { (lib.d2i_X509)(null_mut(), &raw mut t, int_len(der)?.into()) };
        let certificate = lib
            .own(p, "Failed to parse X.509 certificate")
            .map_err(|_e| Errno::EBADMSG)?;
        if t == der.as_ptr_range().end {
            Ok(Self(certificate))
        } else {
            Err(Errno::EBADMSG)
        }
    }

    fn functions(&self) -> Result<(&'static LibCrypto, &'static ChainFunctions)> {
        let lib = self.0.lib;
        Ok((lib, lib.chain.as_ref().ok_or(Errno::EOPNOTSUPP)?))
    }

    fn name(&self) -> *const X509_NAME {
        // SAFETY: the certificate is valid, and has a name in any case.
        unsafe { (self.0.lib.X509_get_subject_name)(self.0.p) }
    }

    /// Whom the certificate is for, in DER
    pub fn subject_name(&self) -> Result<Vec<u8>> {
        let (lib, c) = self.functions()?;
        // SAFETY: the name is a part of the certificate.
        unsafe { lib.to_der_of(self.name(), c.i2d_X509_NAME) }
    }

    /// The last common name of the subject, which is the most specific one, in UTF-8
    pub fn common_name(&self) -> Option<Vec<u8>> {
        let (lib, c) = self.functions().ok()?;
        let name = self.name();
        let mut last = None;
        let mut i = -1;
        loop {
            // SAFETY: the name is valid, and the search goes on after `i`.
            i = unsafe { (c.X509_NAME_get_index_by_NID)(name, NID_COMMON_NAME, i) };
            if i < 0 {
                break;
            }
            last = Some(i);
        }
        // SAFETY: there is an entry with this number.
        let entry = unsafe { (c.X509_NAME_get_entry)(name, last?) };
        // SAFETY: the entry is a part of the name.
        let value = unsafe { (c.X509_NAME_ENTRY_get_data)(entry) };
        let mut text = null_mut();
        // SAFETY: the library allocates the text, and says how long it is.
        let n = unsafe { (c.ASN1_STRING_to_UTF8)(&raw mut text, value) };
        let Ok(n) = usize::try_from(n) else {
            lib.clear_errors();
            return None;
        };
        // SAFETY: that is the size of the text, which is ours.
        Some(unsafe { lib.take_buffer(text, n) })
    }

    /// Names of hosts and addresses. None if there are none, or none that make sense.
    pub fn alternative_names(&self) -> Vec<AlternativeName> {
        let Ok((lib, c)) = self.functions() else {
            return Vec::new();
        };
        // SAFETY: the certificate is valid, and the type is the one that belongs to the number.
        let names =
            unsafe { (c.X509_get_ext_d2i)(self.0.p, NID_SUBJECT_ALT_NAME, null_mut(), null_mut()) };
        if names.is_null() {
            lib.clear_errors();
            return Vec::new();
        }
        let names = Owned { p: names, lib };
        // SAFETY: names are a stack.
        let n = unsafe { (c.OPENSSL_sk_num)(names.p.cast()) };
        (0..n)
            .filter_map(|i| {
                let mut kind = 0;
                // SAFETY: there is a name with this number.
                let name = unsafe { (c.OPENSSL_sk_value)(names.p.cast(), i) };
                // SAFETY: the name is valid, and the value is a part of it.
                let value = unsafe { (c.GENERAL_NAME_get0_value)(name, &raw mut kind) };
                let make = match kind {
                    GEN_DNS => AlternativeName::Dns,
                    GEN_IPADD => AlternativeName::Ip,
                    _ => return None,
                };
                // SAFETY: the values of these two kinds are strings.
                let size = unsafe { (c.ASN1_STRING_length)(value) };
                // SAFETY: as above.
                let data = unsafe { (c.ASN1_STRING_get0_data)(value) };
                let size = usize::try_from(size).ok()?;
                if data.is_null() || size == 0 {
                    return Some(make(Vec::new()));
                }
                // SAFETY: that is the size of the data.
                Some(make(
                    unsafe { std::slice::from_raw_parts(data, size) }.to_vec(),
                ))
            })
            .collect()
    }

    /// `X509_check_host()`. Without other names of hosts `common_name` has it look at that, which OpenSSL 4 does not do unless it is told.
    pub fn check_host(&self, host: &str, common_name: bool) -> bool {
        let Ok((lib, c)) = self.functions() else {
            return false;
        };
        // An empty one would stand for a string that ends with a NUL.
        if host.is_empty() {
            return false;
        }
        let mut flags = X509_CHECK_FLAG_NO_PARTIAL_WILDCARDS;
        if common_name {
            flags |= X509_CHECK_FLAG_ALWAYS_CHECK_SUBJECT;
        }
        // SAFETY: the certificate is valid, and the name comes with its size.
        let r = unsafe {
            (c.X509_check_host)(
                self.0.p,
                host.as_ptr().cast(),
                host.len(),
                flags,
                null_mut(),
            )
        };
        lib.clear_errors();
        r == 1
    }

    pub fn check_ip(&self, address: IpAddr) -> bool {
        let Ok((lib, c)) = self.functions() else {
            return false;
        };
        let bytes = match address {
            IpAddr::V4(a) => a.octets().to_vec(),
            IpAddr::V6(a) => a.octets().to_vec(),
        };
        // SAFETY: the certificate is valid, and the address comes with its size.
        let r = unsafe { (c.X509_check_ip)(self.0.p, bytes.as_ptr(), bytes.len(), 0) };
        lib.clear_errors();
        r == 1
    }

    pub fn key(&self) -> Result<CertificateKey> {
        let (lib, c) = self.functions()?;
        // SAFETY: the certificate is valid, and the key is a part of it.
        let key = unsafe { (c.X509_get_X509_PUBKEY)(self.0.p) };
        let (mut bits, mut size, mut algorithm) = (null(), 0, null());
        // SAFETY: the key is valid, and what comes back are parts of it.
        let r = unsafe {
            (c.X509_PUBKEY_get0_param)(
                null_mut(),
                &raw mut bits,
                &raw mut size,
                &raw mut algorithm,
                key,
            )
        };
        lib.check(r == 1, "Failed to get key of certificate")?;
        let size = usize::try_from(size).map_err(|_e| Errno::EBADMSG)?;
        let bits = if bits.is_null() {
            Vec::new()
        } else {
            // SAFETY: that is the size of the key.
            unsafe { std::slice::from_raw_parts(bits, size) }.to_vec()
        };
        // SAFETY: the algorithm is a part of the certificate.
        let algorithm = unsafe { lib.to_der_of(algorithm, c.i2d_X509_ALGOR) }?;
        Ok(CertificateKey {
            // SAFETY: as above.
            info: unsafe { lib.to_der_of(key, c.i2d_X509_PUBKEY) }?,
            algorithm: contents(&algorithm).to_vec(),
            bits,
        })
    }

    /// Whether its owner may use the key to sign something other than certificates. Without a word about that he may.
    pub fn allows_digital_signature(&self) -> bool {
        self.functions().is_ok_and(|(lib, c)| {
            // SAFETY: the certificate is valid.
            let usage = unsafe { (c.X509_get_key_usage)(self.0.p) };
            lib.clear_errors();
            usage & KU_DIGITAL_SIGNATURE != 0
        })
    }

    /// Whether it looks as if it had signed itself: `EXFLAG_SS`
    pub fn is_self_signed(&self) -> bool {
        const EXFLAG_SS: u32 = 0x2000;
        self.functions().is_ok_and(|(lib, c)| {
            // SAFETY: the certificate is valid.
            let flags = unsafe { (c.X509_get_extension_flags)(self.0.p) };
            lib.clear_errors();
            flags & EXFLAG_SS != 0
        })
    }

    /// How many bits of work the key is worth, by which security levels go. 0 for one that the library does not know.
    pub fn key_strength(&self) -> i32 {
        let Ok((_, c)) = self.functions() else {
            return 0;
        };
        x509_get_pubkey(self).map_or(0, |key| {
            // SAFETY: the key is valid.
            unsafe { (c.EVP_PKEY_get_security_bits)(key.0.p) }
        })
    }

    /// The same of the signature on the certificate
    pub fn signature_strength(&self) -> i32 {
        let Ok((lib, c)) = self.functions() else {
            return 0;
        };
        let mut bits = -1;
        // SAFETY: the certificate is valid, and whoever does not want to know something may say so.
        unsafe {
            (c.X509_get_signature_info)(self.0.p, null_mut(), null_mut(), &raw mut bits, null_mut())
        };
        lib.clear_errors();
        bits
    }
}

impl LibCrypto {
    /// To be called when reading PEM has failed: whether there is nothing left, and not one that it cannot read
    fn is_at_end_of_pem(&self) -> bool {
        const ERR_LIB_PEM: c_ulong = 9;
        const PEM_R_NO_START_LINE: c_ulong = 108;
        // SAFETY: the function takes no arguments.
        let e = unsafe { (self.ERR_peek_last_error)() };
        self.clear_errors();
        (e >> 23 & 0xff, super::err_get_reason(e)) == (ERR_LIB_PEM, PEM_R_NO_START_LINE)
    }

    /// # Safety
    /// The object is valid, and the function the one for its type.
    unsafe fn to_der_of<T>(&self, object: *const T, convert: super::ToDer<T>) -> Result<Vec<u8>> {
        let mut der = null_mut();
        // SAFETY: the library allocates the buffer, and says how long it is.
        let size = unsafe { convert(object, &raw mut der) };
        self.check(size > 0, "Failed to convert to DER")?;
        let size = usize::try_from(size).map_err(|_e| Errno::EBADMSG)?;
        // SAFETY: that is the size of the buffer, which is ours.
        Ok(unsafe { self.take_buffer(der, size) })
    }
}
