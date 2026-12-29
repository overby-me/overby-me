//! `src/shared/fsprg-openssl.c`: the (seekable) forward-secure pseudorandom generator of B. Poettering, see
//! "Practical Secure Logging: Seekable Sequential Key Generators", <http://eprint.iacr.org/2013/397>.

use crypto_bigint::modular::{BoxedMontyForm, BoxedMontyParams};
use crypto_bigint::{BoxedUint, ConcatenatingMul, Limb, NonZero, Odd};
use crypto_primes::{Flavor, is_prime};
use sd_basic::memory_util::explicit_bzero_safe;
use sd_basic::sha256::Sha256;
use sd_basic::{Errno, Result};
use zeroize::{Zeroize, Zeroizing};

pub const FSPRG_RECOMMENDED_SECPAR: u16 = 1536;
pub const FSPRG_RECOMMENDED_SEEDLEN: usize = 96 / 8;

const RND_GEN_P: u32 = 0x01;
const RND_GEN_Q: u32 = 0x02;
const RND_GEN_X: u32 = 0x03;

/// A natural number, erased when dropped
type Number = Zeroizing<BoxedUint>;

/// `EIO` is what upstream returns for whatever OpenSSL does not like.
fn from_bytes(bytes: &[u8]) -> Result<Number> {
    BoxedUint::from_be_slice(bytes, bytes.len() as u32 * 8)
        .map(Zeroizing::new)
        .map_err(|_e| Errno::EIO)
}

fn to_bytes(n: &BoxedUint, out: &mut [u8]) -> Result {
    let bytes = Zeroizing::new(n.to_be_bytes());
    let (zeros, bytes) = bytes
        .split_at_checked(bytes.len().saturating_sub(out.len()))
        .ok_or(Errno::EINVAL)?;
    if zeros.iter().any(|b| *b != 0) {
        return Err(Errno::ENOSPC);
    }
    let (padding, end) = out.split_at_mut(out.len() - bytes.len());
    padding.fill(0);
    end.copy_from_slice(bytes);
    Ok(())
}

fn non_zero(n: &BoxedUint) -> Result<NonZero<BoxedUint>> {
    n.to_nz().into_option().ok_or(Errno::EIO)
}

/// A prime number that is not 2, which the crate wants to be told in its own way
struct Prime {
    p: NonZero<BoxedUint>,
    odd: Odd<BoxedUint>,
}

impl Drop for Prime {
    fn drop(&mut self) {
        self.p.zeroize();
        self.odd.zeroize();
    }
}

impl Prime {
    /// x^exponent mod p
    fn pow(&self, x: &BoxedUint, exponent: &BoxedUint) -> Number {
        let params = BoxedMontyParams::new(self.odd.clone());
        let x = BoxedMontyForm::new(x.rem(&self.p), &params);
        Zeroizing::new(x.pow(exponent).retrieve())
    }
}

fn secpar_is_valid(secpar: u16) -> bool {
    secpar.is_multiple_of(16) && (16..=16384).contains(&secpar)
}

pub fn fsprg_secpar_is_valid(secpar: u16) -> bool {
    secpar_is_valid(secpar)
}

/// See [`parse_state`].
///
/// # Panics
///
/// If [`fsprg_secpar_is_valid`] says no.
pub fn fsprg_state_size(secpar: u16) -> usize {
    assert!(secpar_is_valid(secpar), "{secpar} is no security parameter");
    2 + 2 * usize::from(secpar) / 8 + 8
}

/// Expands (seed, idx) into a deterministic pseudorandom byte stream.
fn det_randomize(seed: &[u8], idx: u32, out: &mut [u8]) {
    let mut ctx = Sha256::new();
    ctx.process_bytes(seed);
    ctx.process_bytes(idx.to_be_bytes());
    for (ctr, chunk) in out.chunks_mut(32).enumerate() {
        let mut tmp = ctx.clone();
        tmp.process_bytes((ctr as u32).to_be_bytes());
        let mut digest = tmp.finish();
        chunk.copy_from_slice(&digest[..chunk.len()]);
        explicit_bzero_safe(&mut digest);
    }
}

const SMALL_PRIMES: [u64; 9] = [3, 5, 7, 11, 13, 17, 19, 23, 29];

/// Deterministically generates from seed/idx a prime of length (secpar / 2) bits that is 3 mod 4.
fn generate_prime3mod4(secpar: u16, seed: &[u8], idx: u32) -> Result<Prime> {
    let bits = usize::from(secpar) / 2;
    let mut buf = vec![0; bits / 8];
    det_randomize(seed, idx, &mut buf);

    // So that n = pq has the maximum size.
    buf[0] |= 0xc0;
    *buf.last_mut().ok_or(Errno::EINVAL)? |= 0x03;

    let p = from_bytes(&buf);
    explicit_bzero_safe(&mut buf);
    let mut p = p?;
    let product = Limb::from(SMALL_PRIMES.iter().product::<u64>() as u32);
    let product = product.to_nz().into_option().ok_or(Errno::EIO)?;
    loop {
        // Most candidates have a small factor, and that is seen faster this way. Small ones can be such a prime themselves.
        let r = p.rem_limb(product).0 as u64;
        let has_small_factor = bits > 32 && SMALL_PRIMES.iter().any(|s| r.is_multiple_of(*s));
        if !has_small_factor && is_prime(Flavor::Any, &*p) {
            break;
        }
        p = Zeroizing::new(p.wrapping_add(BoxedUint::from(4u8)));
        if p.bit_width() as usize != bits {
            return Err(Errno::EOVERFLOW);
        }
    }
    Ok(Prime {
        p: non_zero(&p)?,
        odd: p.to_odd().into_option().ok_or(Errno::EIO)?,
    })
}

/// Deterministically generates from seed/idx a quadratic residue (mod n).
fn generate_square(secpar: u16, seed: &[u8], idx: u32, n: &NonZero<BoxedUint>) -> Result<Number> {
    let mut buf = vec![0; usize::from(secpar) / 8];
    det_randomize(seed, idx, &mut buf);
    // So that x < n
    buf[0] &= 0x7f;
    let x = from_bytes(&buf);
    explicit_bzero_safe(&mut buf);
    let x = x?;
    if *x >= **n {
        return Err(Errno::EINVAL);
    }
    Ok(Zeroizing::new(x.square_mod(n)))
}

/// 2^m mod phi(p), where p is prime and phi(p) = p - 1.
fn compute_two_pow_mod_phi(m: u64, p: &Prime) -> Result<Number> {
    let phi = non_zero(&p.p.wrapping_sub(BoxedUint::one()))?;
    let mut x = Zeroizing::new(BoxedUint::one_with_precision(p.p.bits_precision()));
    for n in (0..m.checked_ilog2().map_or(0, |n| n + 1)).rev() {
        x = Zeroizing::new(x.square_mod(&phi));
        if m >> n & 1 != 0 {
            x = Zeroizing::new(x.double_mod(&phi));
        }
    }
    Ok(x)
}

/// Composes (xp, xq) in Z_p x Z_q into x in Z_n, with the Chinese remainder theorem.
fn crt_compose(xp: &BoxedUint, xq: &BoxedUint, p: &Prime, q: &Prime) -> Result<Number> {
    let p_inv = p.p.rem(&q.p).invert_odd_mod(&q.odd);
    let p_inv = Zeroizing::new(p_inv.into_option().ok_or(Errno::EIO)?);
    let difference = Zeroizing::new(xq.sub_mod(&xp.rem(&q.p), &q.p));
    let x = Zeroizing::new(difference.mul_mod(&p_inv, &q.p));
    let x = Zeroizing::new(x.concatenating_mul(&*p.p));
    Ok(Zeroizing::new(x.wrapping_add(xp)))
}

fn save_state(
    secpar: u16,
    modulus: &BoxedUint,
    current: &BoxedUint,
    epoch: u64,
    state: &mut [u8],
) -> Result {
    if state.len() != fsprg_state_size(secpar) {
        return Err(Errno::EINVAL);
    }
    let size = usize::from(secpar) / 8;
    state[..2].copy_from_slice(&(secpar / 16 - 1).to_be_bytes());
    to_bytes(modulus, &mut state[2..][..size])?;
    to_bytes(current, &mut state[2 + size..][..size])?;
    state[2 + 2 * size..].copy_from_slice(&epoch.to_be_bytes());
    Ok(())
}

struct State<'a> {
    modulus: &'a [u8],
    current: &'a [u8],
    epoch: u64,
}

/// The serialized state consists of:
/// - header: 2 bytes. Encodes secpar / 16 - 1, where 16 <= secpar <= 16384.
/// - modulus (a.k.a. n): secpar / 8 bytes.
/// - current (a.k.a. x): secpar / 8 bytes.
/// - epoch: 8 bytes.
fn parse_state(state: &[u8]) -> Result<State<'_>> {
    let (header, rest) = state.split_first_chunk().ok_or(Errno::EBADMSG)?;
    let header = u16::from_be_bytes(*header);
    if header >= 1024 {
        return Err(Errno::EBADMSG);
    }
    let secpar = 16 * (header + 1);
    if state.len() != fsprg_state_size(secpar) {
        return Err(Errno::EBADMSG);
    }
    let (numbers, epoch) = rest.split_last_chunk().ok_or(Errno::EBADMSG)?;
    let (modulus, current) = numbers.split_at(numbers.len() / 2);
    Ok(State {
        modulus,
        current,
        epoch: u64::from_be_bytes(*epoch),
    })
}

pub fn fsprg_generate_state(secpar: u16, epoch: u64, seed: &[u8], state: &mut [u8]) -> Result {
    if !secpar_is_valid(secpar) {
        return Err(Errno::EINVAL);
    }

    let p = generate_prime3mod4(secpar, seed, RND_GEN_P)?;
    let q = generate_prime3mod4(secpar, seed, RND_GEN_Q)?;
    let n = Zeroizing::new(p.p.concatenating_mul(&*q.p));
    if n.bit_width() != u32::from(secpar) {
        return Err(Errno::EIO);
    }

    let mut x = generate_square(secpar, seed, RND_GEN_X, &non_zero(&n)?)?;
    if epoch != 0 {
        // x^(2^epoch), modulo p and q
        let xp = p.pow(&x, &*compute_two_pow_mod_phi(epoch, &p)?);
        let xq = q.pow(&x, &*compute_two_pow_mod_phi(epoch, &q)?);
        x = crt_compose(&xp, &xq, &p, &q)?;
    }
    save_state(secpar, &n, &x, epoch, state)
}

pub fn fsprg_evolve(state: &mut [u8]) -> Result {
    let s = parse_state(state)?;
    let n = non_zero(&*from_bytes(s.modulus)?)?;
    let x = from_bytes(s.current)?;
    let (size, epoch) = (s.current.len(), s.epoch.wrapping_add(1));

    let x = Zeroizing::new(x.square_mod(&n));
    to_bytes(&x, &mut state[2 + size..][..size])?;
    state[2 + 2 * size..].copy_from_slice(&epoch.to_be_bytes());
    Ok(())
}

pub fn fsprg_get_epoch(state: &[u8]) -> Result<u64> {
    Ok(parse_state(state)?.epoch)
}

pub fn fsprg_get_key(state: &[u8], key: &mut [u8]) -> Result {
    parse_state(state)?;
    det_randomize(&state[2..], 0, key);
    Ok(())
}

#[cfg(test)]
#[path = "tests/fsprg.rs"]
mod tests;
