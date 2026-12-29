//! yescrypt and scrypt themselves, after `lib/alg-yescrypt-opt.c` of libxcrypt. Without a shared ROM, which the
//! library does not offer to its callers either.

use sd_basic::{Errno, Result};
use sha2::Sha256;

use crate::hash::{digest, hmac, pbkdf2_sha256};
use crate::memory::Memory;
use crate::vector::{Native, Vector};

/// scrypt with more time than the standard allows.
const WORM: u32 = 1;
const RW: u32 = 2;
const MODE_MASK: u32 = 3;
/// `YESCRYPT_RW_DEFAULTS`: the only variant that is implemented, with 6 rounds, 4 lanes of 2 words and 12 KiB.
pub const DEFAULT_FLAGS: u32 = RW | 0x004 | 0x010 | 0x020 | 0x080;
/// Only inside: a first pass with less memory, whose result replaces the password.
const PREHASH: u32 = 0x1000_0000;

pub struct Parameters {
    pub flags: u32,
    pub n: u64,
    pub r: u32,
    pub p: u32,
    pub t: u32,
}

/// 64 bytes, whose words are arranged for the diagonals of Salsa20.
#[derive(Clone, Copy)]
#[repr(align(64))]
struct Block<V>([V; 4]);

impl<V: Vector> Block<V> {
    fn zero() -> Self {
        Self([V::from_words([0; 4]); 4])
    }

    fn from_bytes(bytes: &[u8; 64]) -> Self {
        let words = bytes.as_chunks().0;
        Self(std::array::from_fn(|i| {
            V::from_words(std::array::from_fn(|j| {
                u32::from_le_bytes(words[(4 * i + j) * 5 % 16])
            }))
        }))
    }

    fn to_bytes(self) -> [u8; 64] {
        let mut bytes = [0; 64];
        let words = bytes.as_chunks_mut().0;
        for (i, vector) in self.0.iter().enumerate() {
            for (j, word) in vector.to_words().iter().enumerate() {
                words[(4 * i + j) * 5 % 16] = word.to_le_bytes();
            }
        }
        bytes
    }

    #[inline(always)]
    fn xor(self, other: &Self) -> Self {
        Self(std::array::from_fn(|i| self.0[i].xor(other.0[i])))
    }

    #[inline(always)]
    fn salsa20<const DOUBLE_ROUNDS: usize>(self) -> Self {
        let [mut a, mut b, mut c, mut d] = self.0;
        for _ in 0..DOUBLE_ROUNDS {
            b = b.mix::<7, 25>(a, d);
            c = c.mix::<9, 23>(b, a);
            d = d.mix::<13, 19>(c, b);
            a = a.mix::<18, 14>(d, c);
            (b, c, d) = (b.turn_1(), c.turn_2(), d.turn_3());
            d = d.mix::<7, 25>(a, b);
            c = c.mix::<9, 23>(d, a);
            b = b.mix::<13, 19>(c, d);
            a = a.mix::<18, 14>(b, c);
            (b, c, d) = (b.turn_3(), c.turn_2(), d.turn_1());
        }
        let [w, x, y, z] = self.0;
        Self([a.add(w), b.add(x), c.add(y), d.add(z)])
    }
}

/// `integerify()`: which block comes next.
#[inline(always)]
fn low_word<V: Vector>(block: &Block<V>) -> usize {
    block.0[0].low() as u32 as usize
}

const ENTRIES: usize = 256;

/// One of three tables of 4 KiB.
#[derive(Clone, Copy)]
#[repr(align(64))]
struct Table<V>([V; ENTRIES]);

/// The three tables as pairs of blocks.
const TABLES_N: usize = 3 * ENTRIES / 4 / 2;

/// `PWXFORM` with its tables, which change with every use.
struct Transform<'a, V> {
    a: &'a mut [V; ENTRIES],
    b: &'a mut [V; ENTRIES],
    c: &'a mut [V; ENTRIES],
    /// Which group of 16 entries of `c` is written next.
    group: usize,
}

impl<'a, V: Vector> Transform<'a, V> {
    /// Also changes the first 128 bytes of `bytes`.
    fn new(tables: &'a mut [Table<V>; 3], bytes: &mut [u8], xy: &mut [Block<V>]) -> Result<Self> {
        let mut blocks = Memory::new(Block::zero(), 2 * TABLES_N)?;
        fill(&mut bytes[..128], &mut blocks, &mut xy[..4], None);
        for (table, blocks) in tables.iter_mut().zip(blocks.chunks(ENTRIES / 4)) {
            for (entries, block) in table.0.as_chunks_mut().0.iter_mut().zip(blocks) {
                *entries = block.0;
            }
        }
        let [Table(c), Table(b), Table(a)] = tables;
        Ok(Self { a, b, c, group: 0 })
    }

    #[inline(always)]
    fn round(&self, x: Block<V>) -> Block<V> {
        Block(x.0.map(|v| {
            let low = v.low();
            let a = self.a[(low >> 4) as usize % ENTRIES];
            let b = self.b[(low >> 36) as usize % ENTRIES];
            v.multiply(a, b)
        }))
    }

    #[inline(always)]
    fn apply(&mut self, x: Block<V>) -> Block<V> {
        let mut x = self.round(x);
        for i in 0..4 {
            x = self.round(x);
            let at = self.group % (ENTRIES / 16) * 16 + 4 * i;
            self.c[at..at + 4].copy_from_slice(&x.0);
        }
        x = self.round(x);
        self.group += 1;
        std::mem::swap(&mut self.a, &mut self.c);
        std::mem::swap(&mut self.b, &mut self.c);
        x
    }
}

// The functions that mix blocks take 2 * r of them. They return which one is next.

fn blockmix_salsa8<V: Vector>(input: &[Block<V>], out: &mut [Block<V>]) -> usize {
    let mut x = input[input.len() - 1];
    let (even, odd) = out.split_at_mut(input.len() / 2);
    for ((pair, even), odd) in input.as_chunks::<2>().0.iter().zip(even).zip(odd) {
        x = x.xor(&pair[0]).salsa20::<4>();
        *even = x;
        x = x.xor(&pair[1]).salsa20::<4>();
        *odd = x;
    }
    low_word(&x)
}

fn blockmix_salsa8_xor<V: Vector>(a: &[Block<V>], b: &[Block<V>], out: &mut [Block<V>]) -> usize {
    let mut x = a[a.len() - 1].xor(&b[b.len() - 1]);
    let (even, odd) = out.split_at_mut(a.len() / 2);
    let pairs = a.as_chunks::<2>().0.iter().zip(b.as_chunks::<2>().0);
    for (((a, b), even), odd) in pairs.zip(even).zip(odd) {
        x = x.xor(&a[0]).xor(&b[0]).salsa20::<4>();
        *even = x;
        x = x.xor(&a[1]).xor(&b[1]).salsa20::<4>();
        *odd = x;
    }
    low_word(&x)
}

/// The last block has two rounds of Salsa20 on top.
fn finish_blockmix<V: Vector>(x: Block<V>, last: &mut Block<V>) -> usize {
    *last = x.salsa20::<1>();
    low_word(last)
}

fn blockmix<V: Vector>(
    input: &[Block<V>],
    out: &mut [Block<V>],
    transform: &mut Transform<V>,
) -> usize {
    let last = input.len() - 1;
    let mut x = input[last];
    for (input, out) in input.iter().zip(out.iter_mut()) {
        x = transform.apply(x.xor(input));
        *out = x;
    }
    finish_blockmix(x, &mut out[last])
}

fn blockmix_xor<V: Vector>(
    a: &[Block<V>],
    b: &[Block<V>],
    out: &mut [Block<V>],
    transform: &mut Transform<V>,
) -> usize {
    let last = a.len() - 1;
    let mut x = a[last].xor(&b[last]);
    for ((a, b), out) in a.iter().zip(b).zip(out.iter_mut()) {
        x = transform.apply(x.xor(a).xor(b));
        *out = x;
    }
    finish_blockmix(x, &mut out[last])
}

/// [`blockmix_xor()`] of both into `a`, and their sum into `b`.
fn blockmix_xor_save<V: Vector>(
    a: &mut [Block<V>],
    b: &mut [Block<V>],
    transform: &mut Transform<V>,
) -> usize {
    let last = a.len() - 1;
    let mut x = a[last].xor(&b[last]);
    for (a, b) in a.iter_mut().zip(b) {
        *b = b.xor(a);
        x = transform.apply(x.xor(b));
        *a = x;
    }
    finish_blockmix(x, &mut a[last])
}

fn load<V: Vector>(bytes: &[u8], blocks: &mut [Block<V>]) {
    for (bytes, block) in bytes.as_chunks().0.iter().zip(blocks) {
        *block = Block::from_bytes(bytes);
    }
}

fn store<V: Vector>(blocks: &[Block<V>], bytes: &mut [u8]) {
    for (bytes, block) in bytes.as_chunks_mut().0.iter_mut().zip(blocks) {
        *bytes = block.to_bytes();
    }
}

/// `p2floor()` for what is not zero.
fn power_below(x: usize) -> usize {
    1 << x.ilog2()
}

/// `smix1()`: fills `v`, whose blocks depend on each other. `bytes` are 128 * r, and `xy` twice as much.
fn fill<V: Vector>(
    bytes: &mut [u8],
    v: &mut [Block<V>],
    xy: &mut [Block<V>],
    mut transform: Option<&mut Transform<V>>,
) {
    let size = bytes.len() / 64;
    load(bytes, &mut v[..size]);
    let n = v.len() / size;
    let mut next = 0;
    for i in 0..n {
        let (done, rest) = v.split_at_mut((i + 1) * size);
        let input = &done[i * size..];
        let out = if i == n - 1 {
            &mut xy[..size]
        } else {
            &mut rest[..size]
        };
        next = match &mut transform {
            None => blockmix_salsa8(input, out),
            Some(transform) if i < 2 => blockmix(input, out, transform),
            Some(transform) => {
                // One of those before, of which the later ones are taken more often.
                let below = power_below(i);
                let other = (next % below + i - below) * size;
                blockmix_xor(input, &done[other..other + size], out, transform)
            }
        };
    }
    store(&xy[..size], bytes);
}

/// `smix2()`: reads `v` in an order that depends on the password, and with `save` also writes to it.
fn mix<V: Vector>(
    bytes: &mut [u8],
    v: &mut [Block<V>],
    xy: &mut [Block<V>],
    loops: u64,
    save: bool,
    mut transform: Option<&mut Transform<V>>,
) {
    if loops == 0 {
        return;
    }
    let size = bytes.len() / 64;
    let n = v.len() / size;
    let (mut x, mut y) = xy.split_at_mut(size);
    load(bytes, x);
    let mut next = low_word(&x[size - 1]);
    for _ in 0..loops {
        let at = next % n * size;
        let other = &mut v[at..at + size];
        next = match &mut transform {
            Some(transform) if save => {
                next = blockmix_xor_save(x, other, transform);
                continue;
            }
            Some(transform) => blockmix_xor(x, other, y, transform),
            None => blockmix_salsa8_xor(x, other, y),
        };
        std::mem::swap(&mut x, &mut y);
    }
    store(x, bytes);
}

/// How often [`mix()`] runs in all lanes together and in each of them, `Nloop_all` and `Nloop_rw`.
fn loops(parameters: &Parameters) -> (u64, u64) {
    let (p, t) = (u64::from(parameters.p), u64::from(parameters.t));
    let rw = parameters.flags & RW != 0;
    let mut all = parameters.n / p;
    if rw {
        all = match t {
            0 => all.div_ceil(3),
            1 => (2 * all).div_ceil(3),
            _ => all * (t - 1),
        };
    } else if t == 1 {
        all += all.div_ceil(2);
    } else if t > 1 {
        all *= t;
    }
    let each = if rw { all / p } else { 0 };
    (all.next_multiple_of(2), each.next_multiple_of(2))
}

/// `smix()`: of 128 * r bytes for each of the `p` lanes. The tables are only needed with [`RW`], which also changes
/// the key.
fn smix<V: Vector>(
    bytes: &mut [u8],
    parameters: &Parameters,
    v: &mut [Block<V>],
    xy: &mut [Block<V>],
    tables: &mut [[Table<V>; 3]],
    key: &mut [u8; 32],
) -> Result {
    let size = xy.len() / 2;
    let lanes = parameters.p as usize;
    let n = parameters.n as usize;
    let chunk = (n / lanes) & !1;
    let (all, each) = loops(parameters);

    let mut transforms = Vec::new();
    let mut tables = tables.iter_mut();
    for (i, bytes) in bytes.chunks_mut(size * 64).enumerate() {
        if let Some(tables) = tables.next() {
            transforms.push(Transform::new(tables, bytes, xy)?);
            if i == 0 {
                *key = hmac::<Sha256>(&bytes[bytes.len() - 64..], key);
            }
        }
        let start = i * chunk;
        let end = if i < lanes - 1 { start + chunk } else { n };
        let v = &mut v[start * size..end * size];
        fill(bytes, v, xy, transforms.get_mut(i));
        let v = &mut v[..power_below(end - start) * size];
        mix(bytes, v, xy, each, true, transforms.get_mut(i));
    }
    for (i, bytes) in bytes.chunks_mut(size * 64).enumerate() {
        mix(bytes, v, xy, all - each, false, transforms.get_mut(i));
    }
    Ok(())
}

/// The memory of a run.
struct Buffers<V: Copy> {
    v: Memory<Block<V>>,
    xy: Memory<Block<V>>,
    tables: Memory<[Table<V>; 3]>,
    bytes: Memory<u8>,
}

impl<V: Vector> Buffers<V> {
    fn new(parameters: &Parameters) -> Result<Self> {
        let too_large = Errno::ENOMEM;
        let (r, p) = (parameters.r as usize, parameters.p as usize);
        let n = usize::try_from(parameters.n).map_err(|_e| too_large)?;
        let lane = r.checked_mul(128).ok_or(too_large)?;
        let blocks = r
            .checked_mul(2)
            .and_then(|r| r.checked_mul(n))
            .ok_or(too_large)?;
        let tables = if parameters.flags & RW != 0 { p } else { 0 };
        Ok(Self {
            v: Memory::new(Block::zero(), blocks)?,
            xy: Memory::new(Block::zero(), 4 * r)?,
            tables: Memory::new([Table([V::from_words([0; 4]); ENTRIES]); 3], tables)?,
            bytes: Memory::new(0, lane.checked_mul(p).ok_or(too_large)?)?,
        })
    }
}

fn check(parameters: &Parameters) -> Result {
    let Parameters { flags, n, r, p, t } = *parameters;
    let known = match flags & MODE_MASK {
        0 => flags == 0 && t == 0,
        WORM => flags == WORM,
        RW => flags == DEFAULT_FLAGS && p > 0 && n / u64::from(p) > 3,
        _ => false,
    };
    let in_range = n.is_power_of_two()
        && (4..=u32::MAX.into()).contains(&n)
        && r > 0
        && p > 0
        && u64::from(r) * u64::from(p) < 1 << 30;
    if known && in_range {
        Ok(())
    } else {
        Err(Errno::EINVAL)
    }
}

/// `yescrypt_kdf_body()`
fn run<V: Vector>(
    password: &[u8],
    salt: &[u8],
    parameters: &Parameters,
    buffers: &mut Buffers<V>,
) -> Result<[u8; 32]> {
    let flags = parameters.flags;
    let blocks = 2 * parameters.r as usize * parameters.n as usize;
    let Buffers {
        v,
        xy,
        tables,
        bytes,
    } = buffers;
    let v = &mut v[..blocks];

    let mut key = [0; 32];
    if flags != 0 {
        let name: &[u8] = if flags & PREHASH != 0 {
            b"yescrypt-prehash"
        } else {
            b"yescrypt"
        };
        pbkdf2_sha256(&hmac::<Sha256>(name, password), salt, bytes);
        key.copy_from_slice(&bytes[..32]);
    } else {
        pbkdf2_sha256(password, salt, bytes);
    }

    if flags & RW != 0 || parameters.p == 1 {
        smix(bytes, parameters, v, xy, tables, &mut key)?;
    } else {
        let lane = Parameters {
            p: 1,
            ..*parameters
        };
        for bytes in bytes.chunks_mut(128 * parameters.r as usize) {
            smix(bytes, &lane, v, xy, tables, &mut key)?;
        }
    }

    let mut result = [0; 32];
    let password = if flags != 0 { &key } else { password };
    pbkdf2_sha256(password, bytes, &mut result);
    if flags != 0 && flags & PREHASH == 0 {
        // The last steps are those of SCRAM in RFC 5802.
        result = digest::<Sha256>(&[&hmac::<Sha256>(&result, b"Client Key")]);
    }
    Ok(result)
}

fn derive<V: Vector>(password: &[u8], salt: &[u8], parameters: &Parameters) -> Result<[u8; 32]> {
    check(parameters)?;
    let Parameters { flags, n, r, p, .. } = *parameters;
    let mut buffers = Buffers::<V>::new(parameters)?;
    let share = n / u64::from(p);
    if flags & RW != 0 && share >= 0x100 && share * u64::from(r) >= 0x20000 {
        let first = Parameters {
            flags: flags | PREHASH,
            n: n >> 6,
            t: 0,
            ..*parameters
        };
        let password = run(password, salt, &first, &mut buffers)?;
        run(&password, salt, parameters, &mut buffers)
    } else {
        run(password, salt, parameters, &mut buffers)
    }
}

/// `yescrypt_kdf()` with a result of 32 bytes. `EINVAL` for parameters that do not fit together, `ENOMEM` if they
/// need too much memory.
pub fn yescrypt_kdf(password: &[u8], salt: &[u8], parameters: &Parameters) -> Result<[u8; 32]> {
    derive::<Native>(password, salt, parameters)
}

#[cfg(test)]
#[path = "tests/yescrypt_kdf.rs"]
mod tests;
