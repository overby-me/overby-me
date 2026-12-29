//! Digests and HMAC

use hmac::{Hmac, KeyInit, Mac};
use sd_basic::memory_util::Erased;
use sha1::digest::DynDigest;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Digest {
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
    Sha512_224,
    Sha512_256,
    Sha3_224,
    Sha3_256,
    Sha3_384,
    Sha3_512,
    Md5,
    Sm3,
}

/// Evaluates something with `$D` as the type that belongs to a [`Digest`].
macro_rules! with_digest {
    ($digest:expr, $D:ident => $e:expr) => {{
        macro_rules! with {
            ($T:ty) => {{
                type $D = $T;
                $e
            }};
        }
        match $digest {
            $crate::digest::Digest::Sha1 => with!(sha1::Sha1),
            $crate::digest::Digest::Sha224 => with!(sha2::Sha224),
            $crate::digest::Digest::Sha256 => with!(sha2::Sha256),
            $crate::digest::Digest::Sha384 => with!(sha2::Sha384),
            $crate::digest::Digest::Sha512 => with!(sha2::Sha512),
            $crate::digest::Digest::Sha512_224 => with!(sha2::Sha512_224),
            $crate::digest::Digest::Sha512_256 => with!(sha2::Sha512_256),
            $crate::digest::Digest::Sha3_224 => with!(sha3::Sha3_224),
            $crate::digest::Digest::Sha3_256 => with!(sha3::Sha3_256),
            $crate::digest::Digest::Sha3_384 => with!(sha3::Sha3_384),
            $crate::digest::Digest::Sha3_512 => with!(sha3::Sha3_512),
            $crate::digest::Digest::Md5 => with!(md5::Md5),
            $crate::digest::Digest::Sm3 => with!(sm3::Sm3),
        }
    }};
}
pub(crate) use with_digest;

impl Digest {
    pub const ALL: [Self; 13] = [
        Self::Sha1,
        Self::Sha224,
        Self::Sha256,
        Self::Sha384,
        Self::Sha512,
        Self::Sha512_224,
        Self::Sha512_256,
        Self::Sha3_224,
        Self::Sha3_256,
        Self::Sha3_384,
        Self::Sha3_512,
        Self::Md5,
        Self::Sm3,
    ];

    /// The names that OpenSSL has for it. The case does not matter.
    pub fn names(self) -> &'static [&'static str] {
        match self {
            Self::Sha1 => &["SHA1", "SHA-1", "SSL3-SHA1"],
            Self::Sha224 => &["SHA2-224", "SHA-224", "SHA224"],
            Self::Sha256 => &["SHA2-256", "SHA-256", "SHA256"],
            Self::Sha384 => &["SHA2-384", "SHA-384", "SHA384"],
            Self::Sha512 => &["SHA2-512", "SHA-512", "SHA512"],
            Self::Sha512_224 => &["SHA2-512/224", "SHA-512/224", "SHA512-224"],
            Self::Sha512_256 => &["SHA2-512/256", "SHA-512/256", "SHA512-256"],
            Self::Sha3_224 => &["SHA3-224"],
            Self::Sha3_256 => &["SHA3-256"],
            Self::Sha3_384 => &["SHA3-384"],
            Self::Sha3_512 => &["SHA3-512"],
            Self::Md5 => &["MD5", "SSL3-MD5"],
            Self::Sm3 => &["SM3"],
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|d| d.names().iter().any(|n| n.eq_ignore_ascii_case(name)))
    }

    /// In bytes
    pub fn size(self) -> usize {
        match self {
            Self::Md5 => 16,
            Self::Sha1 => 20,
            Self::Sha224 | Self::Sha512_224 | Self::Sha3_224 => 28,
            Self::Sha256 | Self::Sha512_256 | Self::Sha3_256 | Self::Sm3 => 32,
            Self::Sha384 | Self::Sha3_384 => 48,
            Self::Sha512 | Self::Sha3_512 => 64,
        }
    }

    /// The digest of all of `data`, one after the other
    pub fn digest(self, data: &[&[u8]]) -> Vec<u8> {
        let mut h = Hasher::new(self);
        for d in data {
            h.update(d);
        }
        h.finish()
    }

    /// The HMAC of all of `data`, one after the other
    pub fn hmac(self, key: &[u8], data: &[&[u8]]) -> Erased {
        with_digest!(self, D => {
            // The type of the error is that of ciphers, whose keys have one size.
            let mut mac = Hmac::<D>::new_from_slice(key).expect("HMAC takes keys of any size");
            for d in data {
                mac.update(d);
            }
            Erased::from(mac.finalize().into_bytes().to_vec())
        })
    }
}

/// For data that comes in pieces
pub struct Hasher(Box<dyn DynDigest + Send>);

impl Hasher {
    pub fn new(digest: Digest) -> Self {
        with_digest!(digest, D => Self(Box::new(D::default())))
    }

    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    pub fn finish(self) -> Vec<u8> {
        self.0.finalize().into_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_sizes() {
        for d in Digest::ALL {
            for name in d.names() {
                assert_eq!(Digest::from_name(name), Some(d));
                assert_eq!(Digest::from_name(&name.to_lowercase()), Some(d));
            }
            assert_eq!(d.digest(&[]).len(), d.size());
            assert_eq!(d.hmac(b"", &[]).len(), d.size());
            assert_eq!(d.digest(&[b"ab", b"", b"c"]), d.digest(&[b"abc"]));
        }
        assert_eq!(Digest::from_name("SHA"), None);
        assert_eq!(Digest::from_name(""), None);
    }
}
