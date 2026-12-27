//! `src/shared/fsprg-openssl.c`: the (seekable) forward-secure pseudorandom generator of B. Poettering, see
//! "Practical Secure Logging: Seekable Sequential Key Generators", <http://eprint.iacr.org/2013/397>.

use sd_basic::memory_util::explicit_bzero_safe;
use sd_basic::sha256::Sha256;
use sd_basic::{Errno, Result};

pub const FSPRG_RECOMMENDED_SECPAR: u16 = 1536;
pub const FSPRG_RECOMMENDED_SEEDLEN: usize = 96 / 8;

const RND_GEN_P: u32 = 0x01;
const RND_GEN_Q: u32 = 0x02;
const RND_GEN_X: u32 = 0x03;

/// A natural number in limbs, the least significant one first, without leading zeros. Erased when dropped.
#[derive(Clone, PartialEq, Eq)]
struct Big(Vec<u64>);

impl Drop for Big {
    fn drop(&mut self) {
        erase(&mut self.0);
    }
}

fn erase(v: &mut [u64]) {
    v.fill(0);
    std::hint::black_box(v);
}

/// a := a - b, returns the borrow.
fn sub_limbs(a: &mut [u64], b: &[u64]) -> bool {
    let mut borrow = false;
    let (low, high) = a.split_at_mut(b.len());
    for (x, y) in low.iter_mut().zip(b) {
        let (d, b1) = x.overflowing_sub(*y);
        let (d, b2) = d.overflowing_sub(borrow.into());
        *x = d;
        borrow = b1 | b2;
    }
    for x in high {
        if !borrow {
            break;
        }
        (*x, borrow) = x.overflowing_sub(1);
    }
    borrow
}

/// a := a + b * m, returns the carry out of the limbs of b.
fn add_mul(a: &mut [u64], b: &[u64], m: u64) -> u64 {
    let mut carry = 0u64;
    for (x, y) in a.iter_mut().zip(b) {
        let t = u128::from(*y) * u128::from(m) + u128::from(*x) + u128::from(carry);
        *x = t as u64;
        carry = (t >> 64) as u64;
    }
    carry
}

/// Whether a >= b, of the same length.
fn ge_limbs(a: &[u64], b: &[u64]) -> bool {
    a.iter().rev().ge(b.iter().rev())
}

impl Big {
    fn new(mut v: Vec<u64>) -> Self {
        while v.last() == Some(&0) {
            v.pop();
        }
        Self(v)
    }

    fn from_be_bytes(b: &[u8]) -> Self {
        Self::new(
            b.rchunks(8)
                .map(|c| c.iter().fold(0, |a, x| a << 8 | u64::from(*x)))
                .collect(),
        )
    }

    fn to_be_bytes(&self, out: &mut [u8]) -> Result {
        if self.bits().div_ceil(8) > out.len() {
            return Err(Errno::ENOSPC);
        }
        let limbs = self.0.iter().copied().chain(std::iter::repeat(0));
        for (c, limb) in out.rchunks_mut(8).zip(limbs) {
            let b = limb.to_be_bytes();
            c.copy_from_slice(&b[8 - c.len()..]);
        }
        Ok(())
    }

    fn bits(&self) -> usize {
        self.0
            .last()
            .map_or(0, |l| self.0.len() * 64 - l.leading_zeros() as usize)
    }

    fn bit(&self, i: usize) -> bool {
        self.0.get(i / 64).is_some_and(|l| l >> (i % 64) & 1 != 0)
    }

    fn ge(&self, b: &Self) -> bool {
        if self.0.len() != b.0.len() {
            self.0.len() > b.0.len()
        } else {
            ge_limbs(&self.0, &b.0)
        }
    }

    fn add_word(&mut self, w: u64) {
        let mut carry = w;
        for x in &mut self.0 {
            let (s, c) = x.overflowing_add(carry);
            *x = s;
            carry = c.into();
            if !c {
                return;
            }
        }
        if carry != 0 {
            self.0.push(carry);
        }
    }

    fn sub_word(&self, w: u64) -> Self {
        let mut v = self.0.clone();
        sub_limbs(&mut v, &[w]);
        Self::new(v)
    }

    fn add(&self, b: &Self) -> Self {
        let (long, short) = if self.0.len() >= b.0.len() {
            (self, b)
        } else {
            (b, self)
        };
        let mut v = long.0.clone();
        let n = short.0.len();
        let mut carry = add_mul(&mut v[..n], &short.0, 1);
        for x in &mut v[n..] {
            let (s, c) = x.overflowing_add(carry);
            *x = s;
            carry = c.into();
        }
        v.push(carry);
        Self::new(v)
    }

    fn mul(&self, b: &Self) -> Self {
        let mut v = vec![0; self.0.len() + b.0.len()];
        for (i, m) in self.0.iter().enumerate() {
            v[i + b.0.len()] = add_mul(&mut v[i..i + b.0.len()], &b.0, *m);
        }
        Self::new(v)
    }

    fn rem_word(&self, w: u64) -> u64 {
        self.0.iter().rev().fold(0u64, |r, l| {
            ((u128::from(r) << 64 | u128::from(*l)) % u128::from(w)) as u64
        })
    }

    /// Knuth's algorithm D. `m` is not 0.
    fn rem(&self, m: &Self) -> Self {
        let n = m.0.len();
        if !self.ge(m) {
            return self.clone();
        }
        if n == 1 {
            return Self::new(vec![self.rem_word(m.0[0])]);
        }

        let shift = m.0[n - 1].leading_zeros();
        let shifted = |v: &[u64]| {
            let mut out = Vec::with_capacity(v.len() + 1);
            let mut carry = 0;
            for l in v {
                let t = u128::from(*l) << shift | carry;
                out.push(t as u64);
                carry = t >> 64;
            }
            out.push(carry as u64);
            out
        };
        let mut d = shifted(&m.0);
        d.pop();
        let mut u = shifted(&self.0);

        let (d1, d0) = (u128::from(d[n - 1]), u128::from(d[n - 2]));
        for j in (0..u.len() - n).rev() {
            let top = u128::from(u[j + n]) << 64 | u128::from(u[j + n - 1]);
            let mut q = (top / d1).min(u128::from(u64::MAX));
            let mut r = top - q * d1;
            while r >> 64 == 0 && q * d0 > (r << 64 | u128::from(u[j + n - 2])) {
                q -= 1;
                r += d1;
            }
            // u -= q * d, one too much at worst
            let (mut carry, mut borrow) = (0u128, false);
            for i in 0..=n {
                let p = q * u128::from(d.get(i).copied().unwrap_or(0)) + carry;
                carry = p >> 64;
                let (x, b1) = u[j + i].overflowing_sub(p as u64);
                let (x, b2) = x.overflowing_sub(borrow.into());
                u[j + i] = x;
                borrow = b1 | b2;
            }
            if borrow {
                let c = add_mul(&mut u[j..j + n], &d, 1);
                u[j + n] = u[j + n].wrapping_add(c);
            }
        }

        let mut result = u[..n].to_vec();
        if shift > 0 {
            for i in 0..n {
                let high = if i + 1 < n {
                    u[i + 1] << (64 - shift)
                } else {
                    0
                };
                result[i] = u[i] >> shift | high;
            }
        }
        erase(&mut u);
        erase(&mut d);
        Self::new(result)
    }
}

/// Arithmetic modulo an odd number, on numbers in Montgomery's representation.
struct Montgomery<'a> {
    n: &'a [u64],
    /// -n^-1 mod 2^64
    n0: u64,
    /// R^2 mod n
    rr: Vec<u64>,
}

impl<'a> Montgomery<'a> {
    fn new(n: &'a Big) -> Self {
        let mut inverse = 1u64;
        for _ in 0..6 {
            inverse = inverse.wrapping_mul(2u64.wrapping_sub(n.0[0].wrapping_mul(inverse)));
        }
        let mut rr = vec![0; 2 * n.0.len() + 1];
        rr[2 * n.0.len()] = 1;
        let mut rr = Big(rr).rem(n).0.clone();
        rr.resize(n.0.len(), 0);
        Self {
            n: &n.0,
            n0: inverse.wrapping_neg(),
            rr,
        }
    }

    /// out := a * b / R mod n. `t` is a buffer.
    fn mul(&self, out: &mut [u64], a: &[u64], b: &[u64], t: &mut Vec<u64>) {
        let n = self.n.len();
        t.clear();
        t.resize(n + 2, 0);
        for m in a {
            let c = add_mul(&mut t[..n], b, *m);
            let (s, o) = t[n].overflowing_add(c);
            (t[n], t[n + 1]) = (s, o.into());
            let k = t[0].wrapping_mul(self.n0);
            let c = add_mul(&mut t[..n], self.n, k);
            let (s, o) = t[n].overflowing_add(c);
            t[n] = s;
            t[n + 1] += u64::from(o);
            t.copy_within(1.., 0);
        }
        if t[n] != 0 || ge_limbs(&t[..n], self.n) {
            sub_limbs(&mut t[..=n], self.n);
        }
        out.copy_from_slice(&t[..n]);
    }

    /// base^exponent mod n, for a base that is less than n.
    fn pow(&self, base: &Big, exponent: &Big) -> Big {
        const WINDOW: usize = 4;
        let n = self.n.len();
        let mut t = Vec::new();
        let mut one = vec![0; n];
        one[0] = 1;

        let mut powers = vec![vec![0; n]; 1 << WINDOW];
        let mut padded = base.0.clone();
        padded.resize(n, 0);
        self.mul(&mut powers[0], &one, &self.rr, &mut t);
        for i in 1..powers.len() {
            let (before, rest) = powers.split_at_mut(i);
            if i == 1 {
                self.mul(&mut rest[0], &padded, &self.rr, &mut t);
            } else {
                self.mul(&mut rest[0], &before[i - 1], &before[1], &mut t);
            }
        }

        let mut x = powers[0].clone();
        let mut y = vec![0; n];
        for w in (0..exponent.bits().div_ceil(WINDOW)).rev() {
            for _ in 0..WINDOW {
                self.mul(&mut y, &x, &x, &mut t);
                std::mem::swap(&mut x, &mut y);
            }
            let digit = (0..WINDOW)
                .rev()
                .fold(0, |d, i| d << 1 | usize::from(exponent.bit(w * WINDOW + i)));
            self.mul(&mut y, &x, &powers[digit], &mut t);
            std::mem::swap(&mut x, &mut y);
        }
        self.mul(&mut y, &x, &one, &mut t);

        for v in powers.iter_mut().chain([&mut x, &mut padded, &mut t]) {
            erase(v);
        }
        Big::new(y)
    }
}

/// The odd primes below 4096.
fn small_primes() -> Vec<u64> {
    let mut composite = vec![false; 4096];
    let mut primes = Vec::new();
    for i in (3..composite.len()).step_by(2) {
        if !composite[i] {
            primes.push(i as u64);
            for j in (i * i..composite.len()).step_by(2 * i) {
                composite[j] = true;
            }
        }
    }
    primes
}

/// Miller and Rabin's test, for a number that is 3 (mod 4) and has no small factors.
///
/// Numbers tested here come out of a hash function, for these even a single round fails with a
/// probability of far less than 2^-64.
fn is_probably_prime(n: &Big, primes: &[u64]) -> bool {
    let ctx = Montgomery::new(n);
    let minus_one = n.sub_word(1);
    let exponent = Big::new(
        (0..n.0.len())
            .map(|i| n.0[i] >> 1 | n.0.get(i + 1).copied().unwrap_or(0) << 63)
            .collect(),
    );
    primes.iter().take(12).all(|p| {
        let y = ctx.pow(&Big(vec![*p]), &exponent);
        y.0 == [1] || y == minus_one
    })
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

/// Deterministically generates from seed/idx a prime of length (secpar / 2) bits that is 3 mod 4.
fn generate_prime3mod4(secpar: u16, seed: &[u8], idx: u32) -> Result<Big> {
    let bits = usize::from(secpar) / 2;
    let mut buf = vec![0; bits / 8];
    det_randomize(seed, idx, &mut buf);

    // So that n = pq has the maximum size.
    buf[0] |= 0xc0;
    *buf.last_mut().ok_or(Errno::EINVAL)? |= 0x03;

    let mut p = Big::from_be_bytes(&buf);
    explicit_bzero_safe(&mut buf);

    let primes = small_primes();
    let mut residues: Vec<u64> = primes.iter().map(|s| p.rem_word(*s)).collect();
    loop {
        // A number below the square of the largest one that has no small factor is prime.
        let is_prime = match residues.iter().position(|r| *r == 0) {
            Some(i) => p.0 == [primes[i]],
            None => bits <= 23 || is_probably_prime(&p, &primes),
        };
        if is_prime {
            return Ok(p);
        }

        p.add_word(4);
        if p.bits() != bits {
            return Err(Errno::EOVERFLOW);
        }
        for (r, s) in residues.iter_mut().zip(&primes) {
            *r = (*r + 4) % s;
        }
    }
}

/// Deterministically generates from seed/idx a quadratic residue (mod n).
fn generate_square(secpar: u16, seed: &[u8], idx: u32, n: &Big) -> Result<Big> {
    let mut buf = vec![0; usize::from(secpar) / 8];
    det_randomize(seed, idx, &mut buf);
    // So that x < n
    buf[0] &= 0x7f;
    let x = Big::from_be_bytes(&buf);
    explicit_bzero_safe(&mut buf);
    if x.ge(n) {
        return Err(Errno::EINVAL);
    }
    Ok(x.mul(&x).rem(n))
}

/// 2^m mod phi(p), where p is prime and phi(p) = p - 1.
fn compute_two_pow_mod_phi(m: u64, p: &Big) -> Big {
    let phi = p.sub_word(1);
    let mut x = Big(vec![1]);
    for n in (0..m.checked_ilog2().map_or(0, |n| n + 1)).rev() {
        x = x.mul(&x).rem(&phi);
        if m >> n & 1 != 0 {
            x = x.add(&x).rem(&phi);
        }
    }
    x
}

/// Composes (xp, xq) in Z_p x Z_q into x in Z_n, with the Chinese remainder theorem.
fn crt_compose(xp: &Big, xq: &Big, p: &Big, q: &Big) -> Result<Big> {
    let p_mod_q = p.rem(q);
    if p_mod_q.0.is_empty() {
        return Err(Errno::EIO);
    }
    // The inverse, as q is prime
    let p_inv = Montgomery::new(q).pow(&p_mod_q, &q.sub_word(2));

    // xq - xp (mod q)
    let mut difference = xq.add(q).0.clone();
    sub_limbs(&mut difference, &xp.rem(q).0);
    let x = Big::new(difference).rem(q).mul(&p_inv).rem(q);
    Ok(x.mul(p).add(xp))
}

fn save_state(secpar: u16, modulus: &Big, current: &Big, epoch: u64, state: &mut [u8]) -> Result {
    if state.len() != fsprg_state_size(secpar) {
        return Err(Errno::EINVAL);
    }
    let size = usize::from(secpar) / 8;
    state[..2].copy_from_slice(&(secpar / 16 - 1).to_be_bytes());
    modulus.to_be_bytes(&mut state[2..][..size])?;
    current.to_be_bytes(&mut state[2 + size..][..size])?;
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
    let n = p.mul(&q);
    if n.bits() != usize::from(secpar) {
        return Err(Errno::EIO);
    }

    let mut x = generate_square(secpar, seed, RND_GEN_X, &n)?;
    if epoch != 0 {
        // x^(2^epoch), modulo p and q
        let xp = Montgomery::new(&p).pow(&x.rem(&p), &compute_two_pow_mod_phi(epoch, &p));
        let xq = Montgomery::new(&q).pow(&x.rem(&q), &compute_two_pow_mod_phi(epoch, &q));
        x = crt_compose(&xp, &xq, &p, &q)?;
    }
    save_state(secpar, &n, &x, epoch, state)
}

pub fn fsprg_evolve(state: &mut [u8]) -> Result {
    let s = parse_state(state)?;
    let (n, x) = (Big::from_be_bytes(s.modulus), Big::from_be_bytes(s.current));
    if n.0.is_empty() {
        return Err(Errno::EIO);
    }
    let (size, epoch) = (s.current.len(), s.epoch.wrapping_add(1));

    x.mul(&x)
        .rem(&n)
        .to_be_bytes(&mut state[2 + size..][..size])?;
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
