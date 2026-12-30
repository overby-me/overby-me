//! Marshalling, as tss2-mu does it: integers are big-endian, a TPM2B has a size of 16 bits in front, a TPML a count of
//! 32 bits.

use super::constants::*;
use super::rc::Tss2Rc;
use super::types::*;

pub type Result<T> = std::result::Result<T, Tss2Rc>;

pub trait Marshal {
    fn marshal(&self, out: &mut Vec<u8>);

    fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::new();
        self.marshal(&mut v);
        v
    }
}

pub trait Unmarshal: Sized {
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self>;
}

/// Reads from the front of a buffer.
#[derive(Clone, Debug)]
pub struct Reader<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    pub fn offset(&self) -> usize {
        self.offset
    }

    pub fn remaining(&self) -> &'a [u8] {
        &self.data[self.offset..]
    }

    pub fn is_empty(&self) -> bool {
        self.remaining().is_empty()
    }

    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let v = self
            .remaining()
            .get(..n)
            .ok_or(Tss2Rc::MU_INSUFFICIENT_BUFFER)?;
        self.offset += n;
        Ok(v)
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16> {
        self.bytes(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }

    pub fn u32(&mut self) -> Result<u32> {
        self.bytes(4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn u64(&mut self) -> Result<u64> {
        Ok((u64::from(self.u32()?) << 32) | u64::from(self.u32()?))
    }

    /// The contents of a TPM2B that may have `max` bytes.
    pub fn tpm2b(&mut self, max: usize) -> Result<Vec<u8>> {
        let size = usize::from(self.u16()?);
        if size > max {
            return Err(Tss2Rc::MU_INSUFFICIENT_BUFFER);
        }
        self.bytes(size).map(<[u8]>::to_vec)
    }

    pub fn get<T: Unmarshal>(&mut self) -> Result<T> {
        T::unmarshal(self)
    }

    /// A TPML with `max` elements at most.
    pub fn tpml<T>(
        &mut self,
        max: usize,
        mut element: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        let count = self.u32()? as usize;
        if count > max {
            return Err(Tss2Rc::SYS_MALFORMED_RESPONSE);
        }
        (0..count).map(|_| element(self)).collect()
    }
}

pub fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

pub fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

pub fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_be_bytes());
}

/// A TPM2B with these contents.
///
/// # Panics
/// If they do not fit into the 16 bits of the size. Everything that comes from outside has a limit below that.
#[expect(
    clippy::expect_used,
    reason = "marshalling cannot fail otherwise, and a truncated size would be wrong"
)]
pub fn put_2b(out: &mut Vec<u8>, v: &[u8]) {
    put_u16(
        out,
        u16::try_from(v.len()).expect("TPM2B longer than 65535 bytes"),
    );
    out.extend_from_slice(v);
}

/// A TPM2B around a structure, such as TPM2B_PUBLIC. Not in a buffer of its own, where secrets would stay behind.
///
/// # Panics
/// As `put_2b()`.
#[expect(clippy::expect_used, reason = "as in put_2b()")]
pub fn put_marshalled(out: &mut Vec<u8>, v: &impl Marshal) {
    let start = out.len();
    put_u16(out, 0);
    v.marshal(out);
    let size = u16::try_from(out.len() - start - 2).expect("TPM2B longer than 65535 bytes");
    out[start..start + 2].copy_from_slice(&size.to_be_bytes());
}

pub fn marshal_2b(v: &impl Marshal) -> Vec<u8> {
    let mut out = Vec::new();
    put_marshalled(&mut out, v);
    out
}

/// `marshal_2b()` for a structure with secrets, with so much room that the buffer does not have to grow: that would leave a copy.
pub fn marshal_secret_2b(v: &impl Marshal) -> Vec<u8> {
    let mut out = Vec::with_capacity(TPM2_MAX_COMMAND_SIZE);
    put_marshalled(&mut out, v);
    out
}

/// The contrary of `marshal_2b()`. The structure has to fill the TPM2B.
pub fn unmarshal_2b<T: Unmarshal>(r: &mut Reader<'_>) -> Result<T> {
    let size = usize::from(r.u16()?);
    let mut inner = Reader::new(r.bytes(size)?);
    let v = T::unmarshal(&mut inner)?;
    if !inner.is_empty() {
        return Err(Tss2Rc::MU_INSUFFICIENT_BUFFER);
    }
    Ok(v)
}

fn hash_size(alg: TPM2_ALG_ID) -> Result<usize> {
    match alg {
        TPM2_ALG_NULL => Ok(0),
        TPM2_ALG_SM3_256 | TPM2_ALG_SHA3_256 => Ok(32),
        TPM2_ALG_SHA3_384 => Ok(48),
        TPM2_ALG_SHA3_512 => Ok(64),
        _ => super::hash::digest_size(alg).ok_or(Tss2Rc::MU_BAD_VALUE),
    }
}

impl Marshal for TpmtHa {
    fn marshal(&self, out: &mut Vec<u8>) {
        put_u16(out, self.hash_alg);
        out.extend_from_slice(&self.digest);
    }
}

impl Unmarshal for TpmtHa {
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        let hash_alg = r.u16()?;
        let digest = r.bytes(hash_size(hash_alg)?)?.to_vec();
        Ok(Self { hash_alg, digest })
    }
}

impl Marshal for TpmsPcrSelection {
    fn marshal(&self, out: &mut Vec<u8>) {
        put_u16(out, self.hash);
        out.push(self.size_of_select);
        out.extend_from_slice(
            &self.pcr_select[..usize::from(self.size_of_select).min(TPM2_PCR_SELECT_MAX)],
        );
    }
}

impl Unmarshal for TpmsPcrSelection {
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        let mut s = Self {
            hash: r.u16()?,
            size_of_select: r.u8()?,
            ..Self::default()
        };
        let n = usize::from(s.size_of_select);
        if n > TPM2_PCR_SELECT_MAX {
            return Err(Tss2Rc::MU_INSUFFICIENT_BUFFER);
        }
        s.pcr_select[..n].copy_from_slice(r.bytes(n)?);
        Ok(s)
    }
}

impl Marshal for TpmlPcrSelection {
    fn marshal(&self, out: &mut Vec<u8>) {
        put_u32(out, self.len() as u32);
        self.iter().for_each(|s| s.marshal(out));
    }
}

impl Unmarshal for TpmlPcrSelection {
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        r.tpml(TPM2_NUM_PCR_BANKS, TpmsPcrSelection::unmarshal)
    }
}

/// TPML_DIGEST
pub fn put_digest_list(out: &mut Vec<u8>, digests: &[Tpm2bDigest]) {
    put_u32(out, digests.len() as u32);
    digests.iter().for_each(|d| put_2b(out, d));
}

impl Marshal for TpmtSymDef {
    fn marshal(&self, out: &mut Vec<u8>) {
        put_u16(out, self.algorithm);
        if self.algorithm != TPM2_ALG_NULL {
            put_u16(out, self.key_bits);
            if self.algorithm != TPM2_ALG_XOR {
                put_u16(out, self.mode);
            }
        }
    }
}

impl Unmarshal for TpmtSymDef {
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        let algorithm = r.u16()?;
        match algorithm {
            TPM2_ALG_NULL => Ok(Self::NULL),
            TPM2_ALG_XOR => Ok(Self {
                algorithm,
                key_bits: r.u16()?,
                mode: 0,
            }),
            TPM2_ALG_AES | TPM2_ALG_SM4 | TPM2_ALG_CAMELLIA | TPM2_ALG_TDES => Ok(Self {
                algorithm,
                key_bits: r.u16()?,
                mode: r.u16()?,
            }),
            _ => Err(Tss2Rc::MU_BAD_VALUE),
        }
    }
}

impl Marshal for TpmtScheme {
    fn marshal(&self, out: &mut Vec<u8>) {
        put_u16(out, self.scheme);
        match self.scheme {
            TPM2_ALG_NULL | TPM2_ALG_RSAES => {}
            TPM2_ALG_ECDAA => {
                put_u16(out, self.hash_alg);
                put_u16(out, self.count);
            }
            TPM2_ALG_XOR => {
                put_u16(out, self.hash_alg);
                put_u16(out, self.kdf);
            }
            _ => put_u16(out, self.hash_alg),
        }
    }
}

impl Unmarshal for TpmtScheme {
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        let mut s = Self {
            scheme: r.u16()?,
            ..Self::NULL
        };
        match s.scheme {
            TPM2_ALG_NULL | TPM2_ALG_RSAES => {}
            TPM2_ALG_ECDAA => {
                s.hash_alg = r.u16()?;
                s.count = r.u16()?;
            }
            TPM2_ALG_XOR => {
                s.hash_alg = r.u16()?;
                s.kdf = r.u16()?;
            }
            TPM2_ALG_HMAC
            | TPM2_ALG_RSASSA
            | TPM2_ALG_RSAPSS
            | TPM2_ALG_OAEP
            | TPM2_ALG_ECDSA
            | TPM2_ALG_ECDH
            | TPM2_ALG_SM2
            | TPM2_ALG_ECSCHNORR
            | TPM2_ALG_ECMQV
            | TPM2_ALG_MGF1
            | TPM2_ALG_KDF1_SP800_56A
            | TPM2_ALG_KDF2
            | TPM2_ALG_KDF1_SP800_108 => s.hash_alg = r.u16()?,
            _ => return Err(Tss2Rc::MU_BAD_VALUE),
        }
        Ok(s)
    }
}

/// The parameters without the algorithm that selects them, which is a parameter of its own or part of the structure
/// around it.
impl Marshal for TpmuPublicParms {
    fn marshal(&self, out: &mut Vec<u8>) {
        match self {
            Self::KeyedHash { scheme } => scheme.marshal(out),
            Self::SymCipher { sym } => sym.marshal(out),
            Self::Rsa {
                symmetric,
                scheme,
                key_bits,
                exponent,
            } => {
                symmetric.marshal(out);
                scheme.marshal(out);
                put_u16(out, *key_bits);
                put_u32(out, *exponent);
            }
            Self::Ecc {
                symmetric,
                scheme,
                curve_id,
                kdf,
            } => {
                symmetric.marshal(out);
                scheme.marshal(out);
                put_u16(out, *curve_id);
                kdf.marshal(out);
            }
        }
    }
}

/// Public for the C interface in `examples/mu_interface.rs`.
#[doc(hidden)]
pub fn unmarshal_public_parms(r: &mut Reader<'_>, alg: TPM2_ALG_ID) -> Result<TpmuPublicParms> {
    Ok(match alg {
        TPM2_ALG_KEYEDHASH => TpmuPublicParms::KeyedHash { scheme: r.get()? },
        TPM2_ALG_SYMCIPHER => TpmuPublicParms::SymCipher { sym: r.get()? },
        TPM2_ALG_RSA => TpmuPublicParms::Rsa {
            symmetric: r.get()?,
            scheme: r.get()?,
            key_bits: r.u16()?,
            exponent: r.u32()?,
        },
        TPM2_ALG_ECC => TpmuPublicParms::Ecc {
            symmetric: r.get()?,
            scheme: r.get()?,
            curve_id: r.u16()?,
            kdf: r.get()?,
        },
        _ => return Err(Tss2Rc::MU_BAD_VALUE),
    })
}

impl Marshal for TpmsEccPoint {
    fn marshal(&self, out: &mut Vec<u8>) {
        put_2b(out, &self.x);
        put_2b(out, &self.y);
    }
}

impl Unmarshal for TpmsEccPoint {
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            x: r.tpm2b(TPM2B_ECC_PARAMETER_MAX)?,
            y: r.tpm2b(TPM2B_ECC_PARAMETER_MAX)?,
        })
    }
}

impl Marshal for TpmtPublic {
    fn marshal(&self, out: &mut Vec<u8>) {
        put_u16(out, self.type_());
        put_u16(out, self.name_alg);
        put_u32(out, self.object_attributes);
        put_2b(out, &self.auth_policy);
        self.parameters.marshal(out);
        match &self.unique {
            TpmuPublicId::KeyedHash(v) | TpmuPublicId::Sym(v) | TpmuPublicId::Rsa(v) => {
                put_2b(out, v)
            }
            TpmuPublicId::Ecc(p) => p.marshal(out),
        }
    }
}

impl Unmarshal for TpmtPublic {
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        let alg = r.u16()?;
        let name_alg = r.u16()?;
        let object_attributes = r.u32()?;
        let auth_policy = r.tpm2b(TPM2B_DIGEST_MAX)?;
        let parameters = unmarshal_public_parms(r, alg)?;
        let unique = match alg {
            TPM2_ALG_KEYEDHASH => TpmuPublicId::KeyedHash(r.tpm2b(TPM2B_DIGEST_MAX)?),
            TPM2_ALG_SYMCIPHER => TpmuPublicId::Sym(r.tpm2b(TPM2B_DIGEST_MAX)?),
            TPM2_ALG_RSA => TpmuPublicId::Rsa(r.tpm2b(TPM2B_PUBLIC_KEY_RSA_MAX)?),
            _ => TpmuPublicId::Ecc(r.get()?),
        };
        Ok(Self {
            name_alg,
            object_attributes,
            auth_policy,
            parameters,
            unique,
        })
    }
}

impl Marshal for TpmsSensitiveCreate {
    fn marshal(&self, out: &mut Vec<u8>) {
        put_2b(out, &self.user_auth);
        put_2b(out, &self.data);
    }
}

impl Marshal for TpmtSensitive {
    fn marshal(&self, out: &mut Vec<u8>) {
        put_u16(out, self.sensitive_type);
        put_2b(out, &self.auth_value);
        put_2b(out, &self.seed_value);
        put_2b(out, &self.sensitive);
    }
}

impl Marshal for TpmsNvPublic {
    fn marshal(&self, out: &mut Vec<u8>) {
        put_u32(out, self.nv_index);
        put_u16(out, self.name_alg);
        put_u32(out, self.attributes);
        put_2b(out, &self.auth_policy);
        put_u16(out, self.data_size);
    }
}

impl Unmarshal for TpmsNvPublic {
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            nv_index: r.u32()?,
            name_alg: r.u16()?,
            attributes: r.u32()?,
            auth_policy: r.tpm2b(TPM2B_DIGEST_MAX)?,
            data_size: r.u16()?,
        })
    }
}

impl Marshal for TpmsContext {
    fn marshal(&self, out: &mut Vec<u8>) {
        put_u64(out, self.sequence);
        put_u32(out, self.saved_handle);
        put_u32(out, self.hierarchy);
        put_2b(out, &self.context_blob);
    }
}

impl Unmarshal for TpmsContext {
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            sequence: r.u64()?,
            saved_handle: r.u32()?,
            hierarchy: r.u32()?,
            context_blob: r.tpm2b(TPM2B_CONTEXT_DATA_MAX)?,
        })
    }
}

impl Marshal for TpmtTicket {
    fn marshal(&self, out: &mut Vec<u8>) {
        put_u16(out, self.tag);
        put_u32(out, self.hierarchy);
        put_2b(out, &self.digest);
    }
}

impl Unmarshal for TpmtTicket {
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            tag: r.u16()?,
            hierarchy: r.u32()?,
            digest: r.tpm2b(TPM2B_DIGEST_MAX)?,
        })
    }
}

impl Marshal for TpmtSignature {
    fn marshal(&self, out: &mut Vec<u8>) {
        put_u16(out, self.sig_alg());
        match self {
            Self::Rsa { hash, sig, .. } => {
                put_u16(out, *hash);
                put_2b(out, sig);
            }
            Self::Ecc {
                hash,
                signature_r,
                signature_s,
                ..
            } => {
                put_u16(out, *hash);
                put_2b(out, signature_r);
                put_2b(out, signature_s);
            }
            Self::Hmac(ha) => ha.marshal(out),
            Self::Null => {}
        }
    }
}

impl Unmarshal for TpmtSignature {
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        let sig_alg = r.u16()?;
        Ok(match sig_alg {
            TPM2_ALG_RSASSA | TPM2_ALG_RSAPSS => Self::Rsa {
                sig_alg,
                hash: r.u16()?,
                sig: r.tpm2b(TPM2B_PUBLIC_KEY_RSA_MAX)?,
            },
            TPM2_ALG_ECDSA | TPM2_ALG_ECDAA | TPM2_ALG_SM2 | TPM2_ALG_ECSCHNORR => Self::Ecc {
                sig_alg,
                hash: r.u16()?,
                signature_r: r.tpm2b(TPM2B_ECC_PARAMETER_MAX)?,
                signature_s: r.tpm2b(TPM2B_ECC_PARAMETER_MAX)?,
            },
            TPM2_ALG_HMAC => Self::Hmac(r.get()?),
            TPM2_ALG_NULL => Self::Null,
            _ => return Err(Tss2Rc::MU_BAD_VALUE),
        })
    }
}

impl Unmarshal for TpmsClockInfo {
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            clock: r.u64()?,
            reset_count: r.u32()?,
            restart_count: r.u32()?,
            safe: r.u8()?,
        })
    }
}

impl Unmarshal for TpmsAttest {
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        let magic = r.u32()?;
        let tag = r.u16()?;
        let qualified_signer = r.tpm2b(TPM2B_NAME_MAX)?;
        let extra_data = r.tpm2b(TPM2B_DATA_MAX)?;
        let clock_info = r.get()?;
        let firmware_version = r.u64()?;
        let attested = match tag {
            TPM2_ST_ATTEST_CERTIFY => TpmuAttest::Certify {
                name: r.tpm2b(TPM2B_NAME_MAX)?,
                qualified_name: r.tpm2b(TPM2B_NAME_MAX)?,
            },
            TPM2_ST_ATTEST_CREATION => TpmuAttest::Creation {
                object_name: r.tpm2b(TPM2B_NAME_MAX)?,
                creation_hash: r.tpm2b(TPM2B_DIGEST_MAX)?,
            },
            TPM2_ST_ATTEST_QUOTE => TpmuAttest::Quote {
                pcr_select: r.get()?,
                pcr_digest: r.tpm2b(TPM2B_DIGEST_MAX)?,
            },
            TPM2_ST_ATTEST_COMMAND_AUDIT => TpmuAttest::CommandAudit {
                audit_counter: r.u64()?,
                digest_alg: r.u16()?,
                audit_digest: r.tpm2b(TPM2B_DIGEST_MAX)?,
                command_digest: r.tpm2b(TPM2B_DIGEST_MAX)?,
            },
            TPM2_ST_ATTEST_SESSION_AUDIT => TpmuAttest::SessionAudit {
                exclusive_session: r.u8()?,
                session_digest: r.tpm2b(TPM2B_DIGEST_MAX)?,
            },
            TPM2_ST_ATTEST_TIME => TpmuAttest::Time {
                time: r.u64()?,
                clock_info: r.get()?,
                firmware_version: r.u64()?,
            },
            TPM2_ST_ATTEST_NV => TpmuAttest::Nv {
                index_name: r.tpm2b(TPM2B_NAME_MAX)?,
                offset: r.u16()?,
                nv_contents: r.tpm2b(TPM2B_MAX_NV_BUFFER_MAX)?,
            },
            TPM2_ST_ATTEST_NV_DIGEST => TpmuAttest::NvDigest {
                index_name: r.tpm2b(TPM2B_NAME_MAX)?,
                nv_digest: r.tpm2b(TPM2B_DIGEST_MAX)?,
            },
            _ => return Err(Tss2Rc::MU_BAD_VALUE),
        };
        Ok(Self {
            magic,
            qualified_signer,
            extra_data,
            clock_info,
            firmware_version,
            attested,
        })
    }
}

impl Unmarshal for TpmuCapabilities {
    /// With the capability that selects the variant in front, as in TPMS_CAPABILITY_DATA.
    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        const MAX: usize = TPM2_MAX_CAP_BUFFER;
        Ok(match r.u32()? {
            TPM2_CAP_ALGS => Self::Algorithms(r.tpml(MAX, |r| {
                Ok(TpmsAlgProperty {
                    alg: r.u16()?,
                    alg_properties: r.u32()?,
                })
            })?),
            TPM2_CAP_HANDLES => Self::Handles(r.tpml(MAX, Reader::u32)?),
            TPM2_CAP_COMMANDS => Self::Command(r.tpml(MAX, Reader::u32)?),
            TPM2_CAP_PCRS => Self::AssignedPcr(r.get()?),
            TPM2_CAP_TPM_PROPERTIES => Self::TpmProperties(r.tpml(MAX, |r| {
                Ok(TpmsTaggedProperty {
                    property: r.u32()?,
                    value: r.u32()?,
                })
            })?),
            TPM2_CAP_ECC_CURVES => Self::EccCurves(r.tpml(MAX, Reader::u16)?),
            _ => return Err(Tss2Rc::MU_BAD_VALUE),
        })
    }
}

const TPM2_MAX_CAP_BUFFER: usize = 1024;

#[cfg(test)]
#[path = "../tests/mu.rs"]
mod tests;
