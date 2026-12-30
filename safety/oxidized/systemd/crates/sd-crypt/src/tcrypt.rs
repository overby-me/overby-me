//! TrueCrypt and VeraCrypt volumes, which are only opened.
//!
//! Translated from libcryptsetup's `lib/tcrypt/tcrypt.c`, LGPL-2.1-or-later: Copyright (C) 2012-2026 Red Hat, Inc. and Milan Broz.
//!
//! Such a header does not say what it is. One tries everything until something comes out that has the signature: each hash with each chain
//! of ciphers. These are the kernel's, also AES, which is all right since nobody but root opens volumes.

use std::ffi::CStr;
use std::io::Read;
use std::rc::Rc;

use nix::fcntl::OFlag;
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug, log_error};

use crate::cipher::{Direction, KernelCipher};
use crate::crc32;
use crate::device::{Device, SECTOR_SIZE, read_exact_at};
use crate::hash::Hash;
use crate::params::*;

const SALT: usize = 64;
const ENCRYPTED: usize = 448;
/// Of the encrypted part, from where on it is keys
const KEYS: usize = 192;
const HEADER_KEY: usize = 192;
/// How many bytes of a passphrase count, and as many a key file is folded into. VeraCrypt takes the larger one for longer passphrases.
const POOL: usize = 64;
const POOL_VERACRYPT: usize = 128;
const KEYFILE_MAX: u64 = 1 << 20;

const HIDDEN_OFFSET: u64 = 65536;
/// From the end of the device
const HIDDEN_OFFSET_OLD: u64 = 1536;
const SYSTEM_OFFSET: u64 = 31744;

struct Kdf {
    veracrypt: bool,
    legacy: bool,
    hash: Hash,
    iterations: u32,
    /// With a PIM the iterations are so many, and so many for each.
    pim: (u32, u32),
}

const fn truecrypt(legacy: bool, hash: Hash, iterations: u32) -> Kdf {
    Kdf {
        veracrypt: false,
        legacy,
        hash,
        iterations,
        pim: (0, 0),
    }
}

const fn veracrypt(hash: Hash, iterations: u32, pim: (u32, u32)) -> Kdf {
    Kdf {
        veracrypt: true,
        legacy: false,
        hash,
        iterations,
        pim,
    }
}

const PIM: (u32, u32) = (15000, 1000);
/// For what one boots from
const PIM_BOOT: (u32, u32) = (0, 2048);

const KDFS: [Kdf; 14] = [
    truecrypt(false, Hash::Ripemd160, 2000),
    truecrypt(false, Hash::Ripemd160, 1000),
    truecrypt(false, Hash::Sha512, 1000),
    truecrypt(false, Hash::Whirlpool, 1000),
    truecrypt(true, Hash::Sha1, 2000),
    veracrypt(Hash::Sha512, 500_000, PIM),
    veracrypt(Hash::Whirlpool, 500_000, PIM),
    veracrypt(Hash::Sha256, 500_000, PIM),
    veracrypt(Hash::Sha256, 200_000, PIM_BOOT),
    veracrypt(Hash::Blake2s256, 500_000, PIM),
    veracrypt(Hash::Blake2s256, 200_000, PIM_BOOT),
    veracrypt(Hash::Ripemd160, 655_331, PIM),
    veracrypt(Hash::Ripemd160, 327_661, PIM_BOOT),
    veracrypt(Hash::Streebog512, 500_000, PIM),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Xts,
    Lrw,
    /// The kernel can do this, with whitening.
    CbcTcw,
    /// One chain of blocks around several ciphers. The kernel cannot do this, here and below.
    CbcOuter,
    CbcOld,
}

impl Mode {
    /// As dm-crypt has it, or would have it.
    fn name(self) -> &'static str {
        match self {
            Self::Xts => "xts-plain64",
            Self::Lrw => "lrw-benbi",
            Self::CbcTcw => "cbc-tcw",
            Self::CbcOuter => "cbci-tcrypt",
            Self::CbcOld => "cbc-tcrypt",
        }
    }

    fn is_cbc(self) -> bool {
        !matches!(self, Self::Xts | Self::Lrw)
    }
}

/// One cipher of a chain, and where its parts are in the keys
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Link {
    name: &'static str,
    key: usize,
    block: usize,
    key_at: usize,
    /// The vector, or the second key of XTS
    iv_at: usize,
    /// Vector and whitening, which belong to the key for dm-crypt
    extra: usize,
}

/// Ciphers that encrypt one after the other
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chain {
    mode: Mode,
    links: Vec<Link>,
    /// Of all keys together, in bytes
    pub key_size: usize,
}

impl Chain {
    fn xts(names: &[&'static str]) -> Self {
        let n = names.len();
        let links = names.iter().zip(0..).map(|(name, i)| Link {
            name,
            key: 64,
            block: 16,
            key_at: 32 * i,
            iv_at: 32 * (n + i),
            extra: 0,
        });
        Self {
            mode: Mode::Xts,
            links: links.collect(),
            key_size: 64 * n,
        }
    }

    fn lrw(names: &[&'static str]) -> Self {
        let links = names.iter().zip(0..).map(|(name, i)| Link {
            name,
            key: 48,
            block: 16,
            key_at: 32 + 32 * i,
            iv_at: 0,
            extra: 0,
        });
        Self {
            mode: Mode::Lrw,
            links: links.collect(),
            key_size: 48 * names.len(),
        }
    }

    /// The keys follow each other. Only the last cipher has vector and whitening in addition to its key.
    fn cbc(mode: Mode, ciphers: &[Cbc]) -> Self {
        let mut at = 32;
        let mut links = Vec::with_capacity(ciphers.len());
        for (i, (name, key, block)) in ciphers.iter().enumerate() {
            links.push(Link {
                name,
                key: *key,
                block: *block,
                key_at: at,
                iv_at: 0,
                extra: if i + 1 == ciphers.len() {
                    block + 16
                } else {
                    0
                },
            });
            at += key;
        }
        let largest = ciphers.iter().map(|c| c.2).max().unwrap_or(0);
        Self {
            mode,
            links,
            key_size: at - 32 + largest + 16,
        }
    }

    pub fn name(&self) -> String {
        let names: Vec<&str> = self.links.iter().map(|l| l.name).collect();
        names.join("-")
    }

    pub fn mode(&self) -> &'static str {
        self.mode.name()
    }
}

/// Name, size of the key, and of a block
type Cbc = (&'static str, usize, usize);

/// All of them in the order in which they are tried, and which of them are only for old volumes
fn chains() -> Vec<(bool, Chain)> {
    const AES: Cbc = ("aes", 32, 16);
    const SERPENT: Cbc = ("serpent", 32, 16);
    const TWOFISH: Cbc = ("twofish", 32, 16);
    const BLOWFISH: Cbc = ("blowfish_le", 56, 8);
    let truecrypt: [&[&'static str]; 8] = [
        &["aes"],
        &["serpent"],
        &["twofish"],
        &["twofish", "aes"],
        &["serpent", "twofish", "aes"],
        &["aes", "serpent"],
        &["aes", "twofish", "serpent"],
        &["serpent", "twofish"],
    ];
    let veracrypt: [&[&'static str]; 7] = [
        &["camellia"],
        &["kuznyechik"],
        &["kuznyechik", "camellia"],
        &["twofish", "kuznyechik"],
        &["serpent", "camellia"],
        &["aes", "kuznyechik"],
        &["camellia", "serpent", "kuznyechik"],
    ];
    let mut all: Vec<(bool, Chain)> = Vec::new();
    all.extend(
        truecrypt
            .iter()
            .chain(&veracrypt)
            .map(|n| (false, Chain::xts(n))),
    );
    all.extend(truecrypt.iter().map(|n| (false, Chain::lrw(n))));
    let old: [(Mode, &[Cbc]); 13] = [
        (Mode::CbcTcw, &[AES]),
        (Mode::CbcTcw, &[SERPENT]),
        (Mode::CbcTcw, &[TWOFISH]),
        (Mode::CbcOuter, &[TWOFISH, AES]),
        (Mode::CbcOuter, &[SERPENT, TWOFISH, AES]),
        (Mode::CbcOuter, &[AES, SERPENT]),
        (Mode::CbcOuter, &[AES, TWOFISH, SERPENT]),
        (Mode::CbcOuter, &[SERPENT, TWOFISH]),
        (Mode::CbcTcw, &[("cast5", 16, 8)]),
        (Mode::CbcTcw, &[("des3_ede", 24, 8)]),
        (Mode::CbcOld, &[BLOWFISH]),
        (Mode::CbcOld, &[BLOWFISH, AES]),
        (Mode::CbcOld, &[SERPENT, BLOWFISH, AES]),
    ];
    all.extend(
        old.iter()
            .map(|(mode, ciphers)| (true, Chain::cbc(*mode, ciphers))),
    );
    all
}

impl Link {
    /// The key as dm-crypt wants it, from the keys for all ciphers.
    fn key(&self, mode: Mode, keys: &[u8]) -> Erased {
        let (first, second) = match mode {
            Mode::Xts => ((self.key_at, self.key / 2), (self.iv_at, self.key / 2)),
            Mode::Lrw => ((self.key_at, self.key - 16), (0, 16)),
            _ => ((self.key_at, self.key), (self.iv_at, self.extra)),
        };
        let part = |(at, size): (usize, usize)| &keys[at..at + size];
        Erased::from([part(first), part(second)].concat())
    }

    fn decrypt_header(&self, mode: Mode, keys: &[u8], b: &mut [u8]) -> Result {
        if mode.is_cbc() {
            whiten(b, keys);
        }
        if self.name == "blowfish_le" {
            let cipher = KernelCipher::new("ecb(blowfish)", &keys[self.key_at..][..self.key])?;
            return cbc(&[(cipher, true)], self.block, &keys[..self.block], b);
        }
        let (algorithm, iv) = match mode {
            Mode::Xts => (format!("xts({})", self.name), vec![0; 16]),
            Mode::Lrw => (format!("lrw({})", self.name), 1u128.to_be_bytes().to_vec()),
            _ => (
                format!("cbc({})", self.name),
                keys[self.iv_at..][..self.block].to_vec(),
            ),
        };
        let key = self.key(mode, keys);
        let input = Erased::from(b.to_vec());
        // What dm-crypt has at the end of the key is not the cipher's.
        KernelCipher::new(&algorithm, &key[..self.key])?.crypt(Direction::Decrypt, &iv, &input, b)
    }
}

fn whiten(b: &mut [u8], keys: &[u8]) {
    for (i, b) in b.iter_mut().enumerate() {
        *b ^= keys[8 + i % 8];
    }
}

/// The kernel has Blowfish with the words the other way round.
fn swap_words(b: &mut [u8]) {
    for word in b.as_chunks_mut::<4>().0 {
        word.reverse();
    }
}

/// CBC around ciphers that only do single blocks, the last one first
fn cbc(ciphers: &[(KernelCipher, bool)], block: usize, iv: &[u8], b: &mut [u8]) -> Result {
    let mut previous = iv.to_vec();
    for b in b.chunks_exact_mut(block) {
        let encrypted = b.to_vec();
        for (cipher, swapped) in ciphers.iter().rev() {
            if *swapped {
                swap_words(b);
            }
            let input = Erased::from(b.to_vec());
            cipher.crypt(Direction::Decrypt, &[], &input, b)?;
            if *swapped {
                swap_words(b);
            }
        }
        for (b, p) in b.iter_mut().zip(&previous) {
            *b ^= p;
        }
        previous = encrypted;
    }
    Ok(())
}

impl Chain {
    fn decrypt_header(&self, keys: &[u8], b: &mut [u8]) -> Result {
        if self.mode != Mode::CbcOuter {
            let mut links = self.links.iter().rev();
            return links.try_for_each(|l| l.decrypt_header(self.mode, keys, b));
        }
        whiten(b, keys);
        let cipher = |l: &Link| {
            let key = &keys[l.key_at..][..l.key];
            Ok((KernelCipher::new(&format!("ecb({})", l.name), key)?, false))
        };
        let ciphers = self.links.iter().map(cipher).collect::<Result<Vec<_>>>()?;
        cbc(&ciphers, 16, &keys[..16], b)
    }
}

/// What the header says, after it was decrypted
#[derive(Clone, Debug, PartialEq, Eq)]
struct Header {
    version: u16,
    hidden_volume_size: u64,
    volume_size: u64,
    /// Where the data begins, in bytes
    offset: u64,
    sector_size: u32,
    keys: Erased,
}

impl Header {
    /// `EINVAL` if one of the checksums is wrong.
    fn parse(b: &[u8; ENCRYPTED]) -> Result<Self> {
        let be32 = |at: usize| u32::from_be_bytes(std::array::from_fn(|i| b[at + i]));
        let be64 = |at: usize| u64::from_be_bytes(std::array::from_fn(|i| b[at + i]));
        let version = u16::from_be_bytes([b[4], b[5]]);
        if version > 3 && crc32::crc32(&b[..188]) != be32(188) {
            log_debug!("The checksum of the TrueCrypt header is wrong.");
            return Err(Errno::EINVAL);
        }
        if crc32::crc32(&b[KEYS..]) != be32(8) {
            log_debug!("The checksum of the keys in the TrueCrypt header is wrong.");
            return Err(Errno::EINVAL);
        }
        let or_512 = |n: u64| if n == 0 { 512 } else { n };
        Ok(Self {
            version,
            hidden_volume_size: be64(28),
            volume_size: be64(36),
            offset: or_512(be64(44)),
            sector_size: or_512(be32(64).into()) as u32,
            keys: Erased::from(b[KEYS..].to_vec()),
        })
    }
}

fn read_keyfile(path: &str, pool: &mut [u8]) -> Result {
    let file = std::fs::File::open(path).map_err(|_e| {
        log_error!("Failed to open key file.");
        Errno::EIO
    })?;
    let mut data = Vec::new();
    let r = file.take(KEYFILE_MAX).read_to_end(&mut data);
    let data = Erased::from(data);
    r.map_err(|_e| {
        log_error!("Error reading keyfile {path}.");
        Errno::EIO
    })?;
    let mut state = !0;
    let mut at = 0;
    for b in &data[..] {
        state = crc32::update(state, std::slice::from_ref(b));
        for part in state.to_be_bytes() {
            pool[at] = pool[at].wrapping_add(part);
            at += 1;
        }
        at %= pool.len();
    }
    Ok(())
}

/// What the header key is derived from: the passphrase and the key files, each byte of them added to each other
fn password(p: &TcryptParams<'_>) -> Result<Erased> {
    let long = p.flags & CRYPT_TCRYPT_VERA_MODES != 0 && p.passphrase.len() > POOL;
    let max = if long { POOL_VERACRYPT } else { POOL };
    if p.passphrase.len() > max {
        log_error!("Maximum TCRYPT passphrase length ({max}) exceeded.");
        return Err(Errno::EPERM);
    }
    if p.keyfiles.is_empty() {
        return Ok(Erased::from(p.passphrase.to_vec()));
    }
    let mut pool = Erased::from(vec![0; max]);
    for path in p.keyfiles {
        read_keyfile(path, &mut pool)?;
    }
    for (b, p) in pool.iter_mut().zip(p.passphrase) {
        *b = b.wrapping_add(*p);
    }
    Ok(pool)
}

/// Tries everything on one header. `EPERM` if nothing fits.
fn open_header(b: &[u8; 512], p: &TcryptParams<'_>) -> Result<(Header, Chain)> {
    let has = |flag| p.flags & flag != 0;
    let password = password(p)?;
    let chains = chains();
    for kdf in &KDFS {
        let with_pim = has(CRYPT_TCRYPT_VERA_MODES) && p.veracrypt_pim != 0;
        if kdf.legacy && !has(CRYPT_TCRYPT_LEGACY_MODES)
            || kdf.veracrypt && !has(CRYPT_TCRYPT_VERA_MODES)
            || with_pim && !kdf.veracrypt
        {
            continue;
        }
        let iterations = if with_pim {
            let more = kdf.pim.1.checked_mul(p.veracrypt_pim);
            let all = more.and_then(|m| m.checked_add(kdf.pim.0));
            all.ok_or(Errno::EINVAL)?
        } else {
            kdf.iterations
        };
        log_debug!(
            "Trying {:?} with {iterations} iterations on the TrueCrypt header.",
            kdf.hash
        );
        let keys = kdf
            .hash
            .pbkdf2(&password, &b[..SALT], iterations, HEADER_KEY)?;
        for (legacy, chain) in &chains {
            if *legacy && !has(CRYPT_TCRYPT_LEGACY_MODES) {
                continue;
            }
            let mut plain = Erased::from(b[SALT..].to_vec());
            if let Err(e) = chain.decrypt_header(&keys, &mut plain) {
                log_debug!(
                    "The kernel cannot do {}-{}, skipping: {e}",
                    chain.name(),
                    chain.mode()
                );
                continue;
            }
            if &plain[..4] == b"TRUE" || has(CRYPT_TCRYPT_VERA_MODES) && &plain[..4] == b"VERA" {
                let plain = plain.first_chunk().ok_or(Errno::EINVAL)?;
                return Ok((Header::parse(plain)?, chain.clone()));
            }
        }
    }
    Err(Errno::EPERM)
}

/// Where a partition begins, and how large it is, in sectors. `None` for everything else.
fn partition(device: &Device) -> Option<(u64, u64)> {
    let d = device.devnum().ok()?;
    let of = |what: &str| {
        let path = format!(
            "/sys/dev/block/{}:{}/{what}",
            libc::major(d),
            libc::minor(d)
        );
        sd_basic::fileio::read_one_line_file(&path)
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    of("partition")?;
    Some((of("start")?, of("size")?))
}

/// The partition of a disk with this place and size.
fn find_partition(disk: &Device, start: u64, size: u64) -> Option<Rc<Device>> {
    let d = disk.devnum().ok()?;
    let dir = format!("/sys/dev/block/{}:{}", libc::major(d), libc::minor(d));
    let entries = std::fs::read_dir(dir).ok()?.flatten();
    let devices = entries.filter_map(|e| {
        e.path().join("partition").exists().then_some(())?;
        Device::new(&format!("/dev/{}", e.file_name().to_str()?)).ok()
    });
    devices
        .into_iter()
        .find(|p| partition(p) == Some((start, size)))
}

/// `None` for all that there is: old headers do not say how large the volume is.
fn sectors(bytes: u64) -> Option<u64> {
    Some(bytes / SECTOR_SIZE).filter(|n| *n != 0)
}

/// What a volume is set up from: one table for each cipher, the last cipher is the one next to the disk.
pub struct Setup {
    pub device: Rc<Device>,
    /// In sectors. `None` for all that there is
    pub size: Option<u64>,
    pub offset: u64,
    pub iv_offset: u64,
    /// Somebody else may use the device below, since there are partitions on it.
    pub shared: bool,
    /// Name with mode, and key
    pub ciphers: Vec<(String, Erased)>,
}

/// The header for a system is outside of its partition. It can be about one partition, or about the whole disk. The vectors always count
/// from the beginning of the disk, but somebody may have copied only the partition. This finds out what is most likely. `own` is
/// where the header is.
fn find_system(own: &Device, h: &Header, s: &mut Setup) {
    let size = s.size.take().unwrap_or(0);
    if let Some((start, _)) = partition(&s.device).or_else(|| partition(own)) {
        (s.offset, s.iv_offset) = (0, start);
        return;
    }
    let of = |disk| find_partition(disk, s.iv_offset, size);
    if let Some(p) = of(&s.device).or_else(|| of(own)) {
        log_debug!("The encrypted system is on the partition {}.", p.path());
        s.device = p;
        s.offset = 0;
    } else if s.device.is_same(own) {
        s.shared = true;
        s.size = sectors(h.volume_size);
        log_error!(
            "Cannot determine TCRYPT system partition offset, activating whole encrypted area."
        );
    } else {
        s.offset = 0;
        log_error!(
            "Cannot determine TCRYPT system partition offset, activating device as a system partition."
        );
    }
}

pub struct Tcrypt {
    /// `None` for an active volume, whose header needs a passphrase that nobody has
    header: Option<Header>,
    pub chain: Chain,
    flags: u32,
    /// Where the header is. An active volume may have lost it.
    device: Option<Rc<Device>>,
    active_offset: u64,
}

impl Tcrypt {
    pub fn load(device: &Rc<Device>, p: &TcryptParams<'_>) -> Result<Self> {
        let system = p.flags & CRYPT_TCRYPT_SYSTEM_HEADER != 0;
        let hidden = p.flags & CRYPT_TCRYPT_HIDDEN_HEADER != 0;
        // The header for a system partition is on the disk that it is on.
        let disk = if system && partition(device).is_some() {
            let whole = sd_basic::blockdev_util::block_get_whole_disk(device.devnum()?)?;
            Device::new(&sd_basic::devnum_util::device_path_make_major_minor(
                libc::S_IFBLK,
                whole,
            )?)?
        } else {
            Rc::clone(device)
        };
        let old = disk.size()?.checked_sub(HIDDEN_OFFSET_OLD);
        let offsets = match (system, hidden) {
            (true, _) => vec![Some(SYSTEM_OFFSET)],
            (_, true) => vec![Some(HIDDEN_OFFSET), old],
            _ => vec![Some(0)],
        };
        let mut result = Errno::EIO;
        let fd = disk.open(OFlag::O_RDONLY)?;
        for offset in offsets.into_iter().flatten() {
            let mut b = [0; 512];
            if read_exact_at(std::os::fd::AsFd::as_fd(&fd), &mut b, offset).is_err() {
                continue;
            }
            match open_header(&b, p) {
                Ok((header, chain)) => {
                    return Ok(Self {
                        active_offset: 0,
                        header: Some(header),
                        chain,
                        flags: p.flags,
                        device: Some(Rc::clone(device)),
                    });
                }
                Err(e) => result = e,
            }
        }
        Err(result)
    }

    /// An active volume. The ciphers are those of its tables, from the name of the volume downwards.
    pub fn active(
        ciphers: &[&str],
        mode: &str,
        key_size: usize,
        offset: u64,
        device: Option<&Rc<Device>>,
    ) -> Option<Self> {
        let is = |c: &Chain| {
            c.mode() == mode
                && c.key_size == key_size
                && c.links.iter().map(|l| l.name).eq(ciphers.iter().copied())
        };
        let (_, chain) = chains().into_iter().find(|(_, c)| is(c))?;
        Some(Self {
            header: None,
            chain,
            flags: 0,
            device: device.cloned(),
            active_offset: offset,
        })
    }

    pub fn kind(&self) -> &'static CStr {
        CRYPT_TCRYPT
    }

    /// In sectors
    pub fn data_offset(&self) -> u64 {
        let Some(h) = &self.header else {
            return self.active_offset;
        };
        let hidden = self.flags & CRYPT_TCRYPT_HIDDEN_HEADER != 0;
        let xts = self.chain.mode == Mode::Xts;
        if self.flags & CRYPT_TCRYPT_SYSTEM_HEADER == 0 {
            if xts && h.version < 3 {
                return 1;
            }
            if hidden && !(xts && h.version > 3) {
                // Such a volume ends where the old hidden header begins.
                let end = self
                    .device
                    .as_ref()
                    .and_then(|d| d.size().ok())
                    .unwrap_or(0)
                    .checked_sub(h.hidden_volume_size);
                return end
                    .and_then(|e| e.checked_sub(HIDDEN_OFFSET_OLD))
                    .unwrap_or(0)
                    / SECTOR_SIZE;
            }
        }
        h.offset / SECTOR_SIZE
    }

    fn iv_offset(&self) -> u64 {
        match (self.chain.mode, &self.header) {
            (Mode::Lrw, _) => 0,
            (Mode::Xts, _) | (_, None) => self.data_offset(),
            (_, Some(h)) => h.offset / SECTOR_SIZE,
        }
    }

    pub fn volume_key(&self) -> Result<Erased> {
        let Some(h) = &self.header else {
            log_error!("This function is not supported without TCRYPT header load.");
            return Err(Errno::ENOTSUP);
        };
        let mut all = Erased::from(vec![0; self.chain.key_size]);
        let mut at = 0;
        for l in &self.chain.links {
            let key = l.key(self.chain.mode, &h.keys);
            let end = (at + key.len()).min(all.len());
            all[at..end].copy_from_slice(&key[..end - at]);
            at += l.key;
        }
        Ok(all)
    }

    /// `data` is the device with the data, which can be another one than that with the header.
    pub fn setup(&self, data: &Rc<Device>) -> Result<Setup> {
        let h = self.header.as_ref().ok_or(Errno::ENOTSUP)?;
        if !u64::from(h.sector_size).is_multiple_of(SECTOR_SIZE) {
            log_error!(
                "Activation is not supported for {} sector size.",
                h.sector_size
            );
            return Err(Errno::ENOTSUP);
        }
        if matches!(self.chain.mode, Mode::CbcOuter | Mode::CbcOld) {
            log_error!("Kernel does not support activation for this TCRYPT legacy mode.");
            return Err(Errno::ENOTSUP);
        }
        let ciphers = self.chain.links.iter().map(|l| {
            let spec = format!("{}-{}", l.name, self.chain.mode());
            (spec, l.key(self.chain.mode, &h.keys))
        });
        let mut setup = Setup {
            device: Rc::clone(data),
            size: sectors(h.volume_size),
            offset: self.data_offset(),
            iv_offset: self.iv_offset(),
            shared: false,
            ciphers: ciphers.collect(),
        };
        if self.flags & CRYPT_TCRYPT_SYSTEM_HEADER != 0 {
            let own = self.device.as_ref().ok_or(Errno::ENOTSUP)?;
            find_system(own, h, &mut setup);
        } else if self.flags & CRYPT_TCRYPT_HIDDEN_HEADER != 0 {
            setup.size = sectors(h.hidden_volume_size);
        }
        Ok(setup)
    }
}

#[cfg(test)]
#[path = "tests/tcrypt.rs"]
mod tests;
