//! The structures of the TPM 2.0 specification, part 2, as far as upstream uses them.
//!
//! A TPM2B that holds plain bytes is a `Vec<u8>`; its limit is checked when it is read, see `mu`. A TPM2B around a
//! structure does not exist as a type: `mu::marshal_2b()` and `mu::unmarshal_2b()` add and remove the size.

use sd_basic::memory_util::Erased;

use super::constants::*;

pub type Tpm2bDigest = Vec<u8>;
pub type Tpm2bData = Vec<u8>;
pub type Tpm2bNonce = Vec<u8>;
pub type Tpm2bAuth = Vec<u8>;
pub type Tpm2bName = Vec<u8>;
pub type Tpm2bPrivate = Vec<u8>;
pub type Tpm2bEncryptedSecret = Vec<u8>;
pub type Tpm2bSensitiveData = Vec<u8>;
pub type Tpm2bMaxNvBuffer = Vec<u8>;

/// The size of the buffer in the TSS structure of the same name.
pub const TPM2B_DIGEST_MAX: usize = 64;
pub const TPM2B_NONCE_MAX: usize = TPM2B_DIGEST_MAX;
pub const TPM2B_AUTH_MAX: usize = TPM2B_DIGEST_MAX;
/// A TPMT_HA
pub const TPM2B_DATA_MAX: usize = 66;
pub const TPM2B_NAME_MAX: usize = 68;
/// A \_PRIVATE: two TPM2B_DIGEST and a TPM2B_SENSITIVE
pub const TPM2B_PRIVATE_MAX: usize = 1550;
pub const TPM2B_ENCRYPTED_SECRET_MAX: usize = 512;
pub const TPM2B_SENSITIVE_DATA_MAX: usize = 256;
pub const TPM2B_MAX_BUFFER_MAX: usize = TPM2_MAX_DIGEST_BUFFER;
pub const TPM2B_MAX_NV_BUFFER_MAX: usize = TPM2_MAX_NV_BUFFER_SIZE;
pub const TPM2B_ECC_PARAMETER_MAX: usize = TPM2_MAX_ECC_KEY_BYTES;
pub const TPM2B_PUBLIC_KEY_RSA_MAX: usize = TPM2_MAX_RSA_KEY_BYTES;
pub const TPM2B_PRIVATE_KEY_RSA_MAX: usize = TPM2_MAX_RSA_KEY_BYTES / 2 * 5;
pub const TPM2B_CONTEXT_DATA_MAX: usize = TPM2_MAX_CONTEXT_SIZE + 2 + TPM2B_DIGEST_MAX;
pub const TPM2_NUM_PCR_BANKS: usize = 16;
pub const TPML_DIGEST_MAX: usize = 8;

/// `size`, if a structure with a buffer of `max` bytes can take it. C's TPM2B_*_CHECK_SIZE() macros.
pub fn tpm2b_check_size(size: usize, max: usize, name: &str) -> sd_basic::Result<usize> {
    if size > max {
        sd_basic::log_debug!("Size {size} larger than {name} buffer size {max}.");
        return Err(sd_basic::Errno::EINVAL);
    }
    Ok(size)
}

/// A hash algorithm and a digest that has its size.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TpmtHa {
    pub hash_alg: TPM2_ALG_ID,
    pub digest: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub struct TpmsPcrSelection {
    pub hash: TPM2_ALG_ID,
    pub size_of_select: u8,
    pub pcr_select: [u8; TPM2_PCR_SELECT_MAX],
}

pub type TpmlPcrSelection = Vec<TpmsPcrSelection>;

/// TPMT_SYM_DEF and TPMT_SYM_DEF_OBJECT. For TPM2_ALG_XOR `key_bits` is the hash algorithm, for TPM2_ALG_NULL
/// neither of the other fields exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TpmtSymDef {
    pub algorithm: TPM2_ALG_ID,
    pub key_bits: u16,
    pub mode: TPM2_ALG_ID,
}

impl TpmtSymDef {
    pub const NULL: Self = Self {
        algorithm: TPM2_ALG_NULL,
        key_bits: 0,
        mode: 0,
    };
    pub const AES_128_CFB: Self = Self {
        algorithm: TPM2_ALG_AES,
        key_bits: 128,
        mode: TPM2_ALG_CFB,
    };
}

impl Default for TpmtSymDef {
    fn default() -> Self {
        Self::NULL
    }
}

/// TPMT_RSA_SCHEME, TPMT_ECC_SCHEME, TPMT_ASYM_SCHEME, TPMT_SIG_SCHEME, TPMT_KEYEDHASH_SCHEME and TPMT_KDF_SCHEME.
/// Which of the fields exist depends on the scheme, see `details()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TpmtScheme {
    pub scheme: TPM2_ALG_ID,
    pub hash_alg: TPM2_ALG_ID,
    /// TPM2_ALG_ECDAA only
    pub count: u16,
    /// TPM2_ALG_XOR only
    pub kdf: TPM2_ALG_ID,
}

impl TpmtScheme {
    pub const NULL: Self = Self {
        scheme: TPM2_ALG_NULL,
        hash_alg: 0,
        count: 0,
        kdf: 0,
    };

    pub const fn new(scheme: TPM2_ALG_ID, hash_alg: TPM2_ALG_ID) -> Self {
        Self {
            scheme,
            hash_alg,
            count: 0,
            kdf: 0,
        }
    }
}

impl Default for TpmtScheme {
    fn default() -> Self {
        Self::NULL
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TpmuPublicParms {
    KeyedHash {
        scheme: TpmtScheme,
    },
    SymCipher {
        sym: TpmtSymDef,
    },
    Rsa {
        symmetric: TpmtSymDef,
        scheme: TpmtScheme,
        key_bits: u16,
        exponent: u32,
    },
    Ecc {
        symmetric: TpmtSymDef,
        scheme: TpmtScheme,
        curve_id: TPM2_ECC_CURVE,
        kdf: TpmtScheme,
    },
}

impl TpmuPublicParms {
    /// The algorithm that selects the variant.
    pub fn alg(&self) -> TPM2_ALG_ID {
        match self {
            Self::KeyedHash { .. } => TPM2_ALG_KEYEDHASH,
            Self::SymCipher { .. } => TPM2_ALG_SYMCIPHER,
            Self::Rsa { .. } => TPM2_ALG_RSA,
            Self::Ecc { .. } => TPM2_ALG_ECC,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TpmsEccPoint {
    pub x: Vec<u8>,
    pub y: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TpmuPublicId {
    KeyedHash(Vec<u8>),
    Sym(Vec<u8>),
    Rsa(Vec<u8>),
    Ecc(TpmsEccPoint),
}

/// The type is that of `parameters`, which `unique` has to agree with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TpmtPublic {
    pub name_alg: TPM2_ALG_ID,
    pub object_attributes: TPMA_OBJECT,
    pub auth_policy: Vec<u8>,
    pub parameters: TpmuPublicParms,
    pub unique: TpmuPublicId,
}

impl TpmtPublic {
    pub fn type_(&self) -> TPM2_ALG_ID {
        self.parameters.alg()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TpmsSensitiveCreate {
    pub user_auth: Erased,
    pub data: Erased,
}

/// `sensitive` is a TPM2B in all variants of the union, `sensitive_type` tells which.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TpmtSensitive {
    pub sensitive_type: TPM2_ALG_ID,
    pub auth_value: Erased,
    pub seed_value: Erased,
    pub sensitive: Erased,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TpmsNvPublic {
    pub nv_index: TPM2_HANDLE,
    pub name_alg: TPM2_ALG_ID,
    pub attributes: TPMA_NV,
    pub auth_policy: Vec<u8>,
    pub data_size: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TpmsContext {
    pub sequence: u64,
    pub saved_handle: TPM2_HANDLE,
    pub hierarchy: TPM2_HANDLE,
    pub context_blob: Vec<u8>,
}

/// TPMT_TK_CREATION, TPMT_TK_VERIFIED, TPMT_TK_AUTH and TPMT_TK_HASHCHECK
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TpmtTicket {
    pub tag: TPM2_ST,
    pub hierarchy: TPM2_HANDLE,
    pub digest: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TpmtSignature {
    /// TPM2_ALG_RSASSA and TPM2_ALG_RSAPSS
    Rsa {
        sig_alg: TPM2_ALG_ID,
        hash: TPM2_ALG_ID,
        sig: Vec<u8>,
    },
    /// TPM2_ALG_ECDSA, TPM2_ALG_ECDAA, TPM2_ALG_SM2 and TPM2_ALG_ECSCHNORR
    Ecc {
        sig_alg: TPM2_ALG_ID,
        hash: TPM2_ALG_ID,
        signature_r: Vec<u8>,
        signature_s: Vec<u8>,
    },
    Hmac(TpmtHa),
    Null,
}

impl TpmtSignature {
    pub fn sig_alg(&self) -> TPM2_ALG_ID {
        match self {
            Self::Rsa { sig_alg, .. } | Self::Ecc { sig_alg, .. } => *sig_alg,
            Self::Hmac(_) => TPM2_ALG_HMAC,
            Self::Null => TPM2_ALG_NULL,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct TpmsClockInfo {
    pub clock: u64,
    pub reset_count: u32,
    pub restart_count: u32,
    pub safe: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TpmuAttest {
    Certify {
        name: Vec<u8>,
        qualified_name: Vec<u8>,
    },
    Creation {
        object_name: Vec<u8>,
        creation_hash: Vec<u8>,
    },
    Quote {
        pcr_select: TpmlPcrSelection,
        pcr_digest: Vec<u8>,
    },
    CommandAudit {
        audit_counter: u64,
        digest_alg: TPM2_ALG_ID,
        audit_digest: Vec<u8>,
        command_digest: Vec<u8>,
    },
    SessionAudit {
        exclusive_session: u8,
        session_digest: Vec<u8>,
    },
    Time {
        time: u64,
        clock_info: TpmsClockInfo,
        firmware_version: u64,
    },
    Nv {
        index_name: Vec<u8>,
        offset: u16,
        nv_contents: Vec<u8>,
    },
    NvDigest {
        index_name: Vec<u8>,
        nv_digest: Vec<u8>,
    },
}

impl TpmuAttest {
    pub fn tag(&self) -> TPM2_ST {
        match self {
            Self::Certify { .. } => TPM2_ST_ATTEST_CERTIFY,
            Self::Creation { .. } => TPM2_ST_ATTEST_CREATION,
            Self::Quote { .. } => TPM2_ST_ATTEST_QUOTE,
            Self::CommandAudit { .. } => TPM2_ST_ATTEST_COMMAND_AUDIT,
            Self::SessionAudit { .. } => TPM2_ST_ATTEST_SESSION_AUDIT,
            Self::Time { .. } => TPM2_ST_ATTEST_TIME,
            Self::Nv { .. } => TPM2_ST_ATTEST_NV,
            Self::NvDigest { .. } => TPM2_ST_ATTEST_NV_DIGEST,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TpmsAttest {
    pub magic: TPM2_GENERATED,
    pub qualified_signer: Vec<u8>,
    pub extra_data: Vec<u8>,
    pub clock_info: TpmsClockInfo,
    pub firmware_version: u64,
    pub attested: TpmuAttest,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TpmsAlgProperty {
    pub alg: TPM2_ALG_ID,
    pub alg_properties: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TpmsTaggedProperty {
    pub property: TPM2_PT,
    pub value: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TpmuCapabilities {
    Algorithms(Vec<TpmsAlgProperty>),
    Handles(Vec<TPM2_HANDLE>),
    /// TPM2_CAP_COMMANDS
    Command(Vec<TPMA_CC>),
    AssignedPcr(TpmlPcrSelection),
    TpmProperties(Vec<TpmsTaggedProperty>),
    EccCurves(Vec<TPM2_ECC_CURVE>),
}
