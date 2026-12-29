//! Keys on elliptic curves: ECDSA and ECDH

use der::oid::ObjectIdentifier;
use ecdsa::signature::hazmat::{PrehashVerifier, RandomizedPrehashSigner};
use elliptic_curve::sec1::ToSec1Point;
use elliptic_curve::{Generate, PublicKey, SecretKey};
use getrandom::SysRng;
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Curve {
    P192,
    P224,
    P256,
    P384,
    P521,
    BrainpoolP256r1,
    BrainpoolP256t1,
    BrainpoolP384r1,
    BrainpoolP384t1,
}

/// Evaluates something with `$C` as the type of a curve. The crate for P-192 only verifies.
macro_rules! with_curve {
    ($curve:expr, $C:ident => $e:expr) => {
        with_curve!($curve, $C => $e, P192 => { type $C = p192::NistP192; $e })
    };
    ($curve:expr, $C:ident => $e:expr, P192 => $p192:expr) => {{
        macro_rules! with {
            ($T:ty) => {{
                type $C = $T;
                $e
            }};
        }
        match $curve {
            Curve::P192 => $p192,
            Curve::P224 => with!(p224::NistP224),
            Curve::P256 => with!(p256::NistP256),
            Curve::P384 => with!(p384::NistP384),
            Curve::P521 => with!(p521::NistP521),
            Curve::BrainpoolP256r1 => with!(bp256::BrainpoolP256r1),
            Curve::BrainpoolP256t1 => with!(bp256::BrainpoolP256t1),
            Curve::BrainpoolP384r1 => with!(bp384::BrainpoolP384r1),
            Curve::BrainpoolP384t1 => with!(bp384::BrainpoolP384t1),
        }
    }};
}

impl Curve {
    pub const ALL: [Self; 9] = [
        Self::P192,
        Self::P224,
        Self::P256,
        Self::P384,
        Self::P521,
        Self::BrainpoolP256r1,
        Self::BrainpoolP256t1,
        Self::BrainpoolP384r1,
        Self::BrainpoolP384t1,
    ];

    pub const fn oid(self) -> ObjectIdentifier {
        ObjectIdentifier::new_unwrap(match self {
            Self::P192 => "1.2.840.10045.3.1.1",
            Self::P224 => "1.3.132.0.33",
            Self::P256 => "1.2.840.10045.3.1.7",
            Self::P384 => "1.3.132.0.34",
            Self::P521 => "1.3.132.0.35",
            Self::BrainpoolP256r1 => "1.3.36.3.3.2.8.1.1.7",
            Self::BrainpoolP256t1 => "1.3.36.3.3.2.8.1.1.8",
            Self::BrainpoolP384r1 => "1.3.36.3.3.2.8.1.1.11",
            Self::BrainpoolP384t1 => "1.3.36.3.3.2.8.1.1.12",
        })
    }

    pub fn from_oid(oid: ObjectIdentifier) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.oid() == oid)
    }

    /// How long OpenSSL says that a key is
    pub fn bits(self) -> usize {
        match self {
            Self::P521 => 521,
            _ => self.field_size() * 8,
        }
    }

    /// How many bytes a coordinate has.
    pub fn field_size(self) -> usize {
        match self {
            Self::P192 => 24,
            Self::P224 => 28,
            Self::P256 | Self::BrainpoolP256r1 | Self::BrainpoolP256t1 => 32,
            Self::P384 | Self::BrainpoolP384r1 | Self::BrainpoolP384t1 => 48,
            Self::P521 => 66,
        }
    }
}

/// `ENOTRECOVERABLE`, which is what most errors of OpenSSL become.
fn failed(what: impl std::fmt::Display) -> Errno {
    log_debug!("{what}");
    Errno::ENOTRECOVERABLE
}

/// A number of this many bytes, highest one first, `None` if it has more.
fn pad(n: &[u8], size: usize) -> Option<Vec<u8>> {
    let n = &n[n.iter().take_while(|b| **b == 0).count()..];
    let zeros = size.checked_sub(n.len())?;
    Some([&vec![0; zeros][..], n].concat())
}

/// A point that is on its curve, and not at infinity
#[derive(Clone, Debug)]
pub struct EcPublicKey {
    curve: Curve,
    /// Not compressed: 4, then x and y
    point: Vec<u8>,
    /// Whether it was compressed where it comes from. OpenSSL writes it down as it has read it.
    compressed: bool,
}

/// However they are written
impl PartialEq for EcPublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.curve == other.curve && self.point == other.point
    }
}

impl EcPublicKey {
    /// From a point as in SEC 1, compressed or not. `ENOTRECOVERABLE` if it is not on the curve.
    pub fn from_point(curve: Curve, point: &[u8]) -> Result<Self> {
        let compressed = matches!(point.first(), Some(2 | 3));
        let point = with_curve!(curve, C => PublicKey::<C>::from_sec1_bytes(point)
            .map_err(|_e| failed("This is not a point on the curve."))?
            .as_affine()
            .to_sec1_point(false)
            .as_bytes()
            .to_vec());
        Ok(Self {
            curve,
            point,
            compressed,
        })
    }

    /// Both coordinates have the highest byte first, and may be shorter than the field.
    pub fn from_x_y(curve: Curve, x: &[u8], y: &[u8]) -> Result<Self> {
        let pad = |n| pad(n, curve.field_size()).ok_or_else(|| failed("This number is too large."));
        Self::from_point(curve, &[&[4][..], &pad(x)?, &pad(y)?].concat())
    }

    pub fn curve(&self) -> Curve {
        self.curve
    }

    /// Not compressed
    pub fn point(&self) -> &[u8] {
        &self.point
    }

    /// As it was read
    pub fn encoded_point(&self) -> Vec<u8> {
        if self.compressed {
            self.compressed_point()
        } else {
            self.point.clone()
        }
    }

    /// As wide as the field
    pub fn x_y(&self) -> (&[u8], &[u8]) {
        self.point[1..].split_at(self.curve.field_size())
    }

    pub fn compressed_point(&self) -> Vec<u8> {
        let (x, y) = self.x_y();
        let odd = y.last().is_some_and(|b| b & 1 != 0);
        [&[2 + u8::from(odd)], x].concat()
    }

    /// Whether this is an ECDSA signature in DER of data with this digest.
    pub fn verify(&self, hash: &[u8], signature: &[u8]) -> bool {
        with_curve!(self.curve, C => ecdsa::der::Signature::<C>::from_bytes(signature)
            .and_then(ecdsa::Signature::<C>::try_from)
            .is_ok_and(|s| self.verify_::<C, _>(hash, &s)))
    }

    /// The same for the two numbers of the signature.
    pub fn verify_r_s(&self, hash: &[u8], r: &[u8], s: &[u8]) -> bool {
        let size = self.curve.field_size();
        let (Some(r), Some(s)) = (pad(r, size), pad(s, size)) else {
            return false;
        };
        let signature = [r, s].concat();
        with_curve!(self.curve, C => ecdsa::Signature::<C>::from_slice(&signature)
            .is_ok_and(|s| self.verify_::<C, _>(hash, &s)))
    }

    fn verify_<C, S>(&self, hash: &[u8], signature: &S) -> bool
    where
        C: ecdsa::EcdsaCurve + elliptic_curve::CurveArithmetic,
        ecdsa::VerifyingKey<C>: PrehashVerifier<S>,
        elliptic_curve::AffinePoint<C>: elliptic_curve::sec1::FromSec1Point<C> + ToSec1Point<C>,
        elliptic_curve::FieldBytesSize<C>: elliptic_curve::sec1::ModulusSize,
    {
        ecdsa::VerifyingKey::<C>::from_sec1_bytes(&self.point)
            .and_then(|key| key.verify_prehash(hash, signature))
            .is_ok()
    }
}

/// A private key, which has the public one with it
#[derive(Clone)]
pub struct EcPrivateKey {
    /// As wide as the order of the curve
    secret: Erased,
    public: EcPublicKey,
}

impl EcPrivateKey {
    pub fn generate(curve: Curve) -> Result<Self> {
        let secret = with_curve!(curve, C => Erased::from(
            SecretKey::<C>::try_generate_from_rng(&mut SysRng).map_err(failed)?.to_bytes().to_vec()));
        Self::from_secret(curve, &secret)
    }

    /// The number has the highest byte first. `ENOTRECOVERABLE` if it is 0 or too large.
    pub fn from_secret(curve: Curve, secret: &[u8]) -> Result<Self> {
        let secret = pad(secret, curve.field_size())
            .map(Erased::from)
            .ok_or_else(|| failed("This number is too large."))?;
        let point = with_curve!(curve, C => SecretKey::<C>::from_slice(&secret)
            .map_err(|_e| failed("This is not a private key of the curve."))?
            .public_key()
            .as_affine()
            .to_sec1_point(false)
            .as_bytes()
            .to_vec());
        Ok(Self {
            secret,
            public: EcPublicKey {
                curve,
                point,
                compressed: false,
            },
        })
    }

    /// With the public key as it was written down. `None` if it belongs to another one.
    pub fn with_public_key(self, public: EcPublicKey) -> Option<Self> {
        (self.public == public).then_some(Self { public, ..self })
    }

    pub fn secret(&self) -> &[u8] {
        &self.secret
    }

    pub fn public_key(&self) -> &EcPublicKey {
        &self.public
    }

    /// The x coordinate of the point that both keys share. `EINVAL` if they are on different curves.
    pub fn ecdh(&self, peer: &EcPublicKey) -> Result<Erased> {
        if self.public.curve != peer.curve {
            return Err(Errno::EINVAL);
        }
        with_curve!(peer.curve, C => {
            let secret = SecretKey::<C>::from_slice(&self.secret).map_err(failed)?;
            let peer = PublicKey::<C>::from_sec1_bytes(&peer.point).map_err(failed)?;
            Ok(Erased::from(secret.diffie_hellman(&peer).raw_secret_bytes().to_vec()))
        })
    }

    /// An ECDSA signature in DER of data with this digest. The nonce is that of RFC 6979 with some randomness in addition, so
    /// that neither a bad source of random numbers nor a fault that happens twice gives away the key.
    pub fn sign(&self, hash: &[u8]) -> Result<Vec<u8>> {
        with_curve!(
            self.public.curve,
            C => {
                let key = ecdsa::SigningKey::<C>::from_slice(&self.secret).map_err(failed)?;
                let s: ecdsa::Signature<C> =
                    key.sign_prehash_with_rng(&mut SysRng, hash).map_err(failed)?;
                Ok(s.to_der().as_bytes().to_vec())
            },
            P192 => {
                log_debug!("There are no new signatures with P-192.");
                Err(Errno::EOPNOTSUPP)
            }
        )
    }
}
