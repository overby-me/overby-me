//! The hash functions of a TPM, and the key derivation functions built on them (TPM 2.0 part 1, section 11.4.10).

use sd_basic::sha1::Sha1;
use sha2::Digest;

use super::constants::*;

/// The size of a digest, or `None` if it is not a hash algorithm we can calculate.
pub fn digest_size(alg: TPM2_ALG_ID) -> Option<usize> {
    match alg {
        TPM2_ALG_SHA1 => Some(TPM2_SHA1_DIGEST_SIZE),
        TPM2_ALG_SHA256 => Some(TPM2_SHA256_DIGEST_SIZE),
        TPM2_ALG_SHA384 => Some(TPM2_SHA384_DIGEST_SIZE),
        TPM2_ALG_SHA512 => Some(TPM2_SHA512_DIGEST_SIZE),
        _ => None,
    }
}

fn block_size(alg: TPM2_ALG_ID) -> usize {
    if matches!(alg, TPM2_ALG_SHA384 | TPM2_ALG_SHA512) {
        128
    } else {
        64
    }
}

/// A digest of data that comes in pieces.
pub enum Hasher {
    Sha1(Sha1),
    Sha256(sha2::Sha256),
    Sha384(sha2::Sha384),
    Sha512(sha2::Sha512),
}

impl Hasher {
    /// `None` if it is not a hash algorithm we can calculate.
    pub fn new(alg: TPM2_ALG_ID) -> Option<Self> {
        match alg {
            TPM2_ALG_SHA1 => Some(Self::Sha1(Sha1::new())),
            TPM2_ALG_SHA256 => Some(Self::Sha256(sha2::Sha256::new())),
            TPM2_ALG_SHA384 => Some(Self::Sha384(sha2::Sha384::new())),
            TPM2_ALG_SHA512 => Some(Self::Sha512(sha2::Sha512::new())),
            _ => None,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        match self {
            Self::Sha1(d) => d.process_bytes(data),
            Self::Sha256(d) => d.update(data),
            Self::Sha384(d) => d.update(data),
            Self::Sha512(d) => d.update(data),
        }
    }

    pub fn finish(self) -> Vec<u8> {
        match self {
            Self::Sha1(d) => d.finish().to_vec(),
            Self::Sha256(d) => d.finalize().to_vec(),
            Self::Sha384(d) => d.finalize().to_vec(),
            Self::Sha512(d) => d.finalize().to_vec(),
        }
    }
}

/// The digest of all parts one after the other.
pub fn hash(alg: TPM2_ALG_ID, parts: &[&[u8]]) -> Option<Vec<u8>> {
    let mut h = Hasher::new(alg)?;
    parts.iter().for_each(|p| h.update(p));
    Some(h.finish())
}

pub fn hmac(alg: TPM2_ALG_ID, key: &[u8], parts: &[&[u8]]) -> Option<Vec<u8>> {
    let size = block_size(alg);
    let mut block = Vec::with_capacity(size);
    if key.len() > size {
        let digest = hash(alg, &[key])?;
        block.extend_from_slice(&digest);
        erase(digest);
    } else {
        block.extend_from_slice(key);
    }
    block.resize(size, 0);
    let pass = |padding: u8, parts: &[&[u8]]| {
        let padded: Vec<u8> = block.iter().map(|b| b ^ padding).collect();
        let mut all = vec![padded.as_slice()];
        all.extend_from_slice(parts);
        let r = hash(alg, &all);
        erase(padded);
        r
    };
    let inner = pass(0x36, parts)?;
    let outer = pass(0x5c, &[&inner]);
    erase(inner);
    erase(block);
    outer
}

fn erase(mut v: Vec<u8>) {
    sd_basic::memory_util::explicit_bzero_safe(&mut v);
}

/// Cuts off what is too much, and clears the unused bits of the first octet.
fn trim(mut key: Vec<u8>, bits: usize) -> Vec<u8> {
    let size = bits.div_ceil(8);
    sd_basic::memory_util::explicit_bzero_safe(&mut key[size..]);
    key.truncate(size);
    if bits % 8 != 0 {
        key[0] &= (1 << (bits % 8)) - 1;
    }
    key
}

/// KDFa(), in the counter mode of SP 800-108 with HMAC.
pub fn kdfa(
    alg: TPM2_ALG_ID,
    key: &[u8],
    label: &str,
    context_u: &[u8],
    context_v: &[u8],
    bits: usize,
) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bits.div_ceil(8) + digest_size(alg)?);
    let mut counter = 1u32;
    while out.len() < bits.div_ceil(8) {
        let bits = (bits as u32).to_be_bytes();
        let parts: [&[u8]; 6] = [
            &counter.to_be_bytes(),
            label.as_bytes(),
            &[0],
            context_u,
            context_v,
            &bits,
        ];
        let digest = hmac(alg, key, &parts)?;
        out.extend_from_slice(&digest);
        erase(digest);
        counter += 1;
    }
    Some(trim(out, bits))
}

/// KDFe(), after SP 800-56A.
pub fn kdfe(
    alg: TPM2_ALG_ID,
    z: &[u8],
    label: &str,
    party_u: &[u8],
    party_v: &[u8],
    bits: usize,
) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bits.div_ceil(8) + digest_size(alg)?);
    let mut counter = 1u32;
    while out.len() < bits.div_ceil(8) {
        let counter_bytes = counter.to_be_bytes();
        let parts = [&counter_bytes, z, label.as_bytes(), &[0], party_u, party_v];
        let digest = hash(alg, &parts)?;
        out.extend_from_slice(&digest);
        erase(digest);
        counter += 1;
    }
    Some(trim(out, bits))
}

type BlockCipher = Box<dyn Fn(&mut [u8; 16])>;

fn aes_block(key: &[u8]) -> Option<BlockCipher> {
    use aes::cipher::{BlockCipherEncrypt, KeyInit};
    macro_rules! with {
        ($t:ty) => {{
            let c = <$t>::new_from_slice(key).ok()?;
            Some(Box::new(move |b: &mut [u8; 16]| c.encrypt_block(b.into())) as BlockCipher)
        }};
    }
    match key.len() {
        16 => with!(aes::Aes128),
        24 => with!(aes::Aes192),
        32 => with!(aes::Aes256),
        _ => None,
    }
}

/// AES in CFB mode, with feedback of whole blocks. `None` if the key has no valid size.
pub fn aes_cfb(key: &[u8], iv: &[u8; 16], data: &mut [u8], encrypt: bool) -> Option<()> {
    let cipher = aes_block(key)?;
    let mut feedback = *iv;
    for chunk in data.chunks_mut(16) {
        let mut stream = feedback;
        cipher(&mut stream);
        for (i, b) in chunk.iter_mut().enumerate() {
            let input = *b;
            *b ^= stream[i];
            feedback[i] = if encrypt { *b } else { input };
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // NIST SP 800-38A, F.3.13 and F.3.14
    #[test]
    fn cfb128() {
        let key = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        let iv: [u8; 16] = std::array::from_fn(|i| i as u8);
        let plain = [
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
            0x17, 0x2a, 0xae,
        ];
        let mut data = plain;
        aes_cfb(&key, &iv, &mut data, true).unwrap();
        assert_eq!(data[..4], [0x3b, 0x3f, 0xd9, 0x2e]);
        assert_eq!(data[16], 0xc8);
        aes_cfb(&key, &iv, &mut data, false).unwrap();
        assert_eq!(data, plain);
    }

    // RFC 4231, test case 2
    #[test]
    fn hmac_sha512() {
        let h = hmac(
            TPM2_ALG_SHA512,
            b"Jefe",
            &[b"what do ya want ", b"for nothing?"],
        )
        .unwrap();
        assert_eq!(h[..8], [0x16, 0x4b, 0x7a, 0x7b, 0xfc, 0xf8, 0x19, 0xe2]);
    }
}
