//! BitLocker volumes, which are only opened.
//!
//! Translated from libcryptsetup's `lib/bitlk/bitlk.c`, LGPL-2.1-or-later: Copyright (C) 2019-2026 Red Hat, Inc., Milan Broz and Vojtech
//! Trefny.

use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug, log_error, log_notice};

use crate::aes_ccm::{NONCE, TAG, unwrap_key};
use crate::cipher::CipherSpec;
use crate::crc32::crc32;
use crate::device::{Device, SECTOR_SIZE};
use crate::hash::{Hash, same_secret};

/// Of each of the three copies of the metadata
const METADATA_SIZE: u64 = 64 * 1024;
const BLOCK_HEADER: usize = 64;
const HEADERS: usize = BLOCK_HEADER + 48;
const VALIDATION: usize = 88;
const ENTRY_HEADER: usize = 8;
const VMK_HEADER: usize = 28;
/// Before a key, inside of what is encrypted
const KEY_HEADER: usize = 12;

const STATE_NORMAL: u16 = 4;
const GUID_NORMAL: &str = "4967d63b-2e29-4ad8-8399-f6a339e3d001";
const GUID_ENCRYPT_ON_WRITE: &str = "92a84d3b-dd80-4d0e-9e4e-b1e3284eaed8";

const ENTRY_PROPERTY: u16 = 0;
const ENTRY_VMK: u16 = 2;
const ENTRY_FVEK: u16 = 3;
const ENTRY_STARTUP_KEY: u16 = 6;
const ENTRY_VOLUME_HEADER: u16 = 0xf;
const ENTRY_VOLUME_GUID: u16 = 0x19;

const VALUE_KEY: u16 = 1;
const VALUE_STRING: u16 = 2;
const VALUE_STRETCH_KEY: u16 = 3;
const VALUE_USE_KEY: u16 = 4;
const VALUE_ENCRYPTED_KEY: u16 = 5;
const VALUE_TPM_KEY: u16 = 6;
const VALUE_EXTERNAL_KEY: u16 = 9;
const VALUE_RECOVERY_TIME: u16 = 0x15;
const VALUE_GUID: u16 = 0x17;
const VALUE_HINT: u16 = 0x18;

fn le16(b: &[u8], at: usize) -> Result<u16> {
    let b = b.get(at..).and_then(<[u8]>::first_chunk);
    b.map(|b| u16::from_le_bytes(*b)).ok_or(Errno::EINVAL)
}

fn le32(b: &[u8], at: usize) -> Result<u32> {
    let b = b.get(at..).and_then(<[u8]>::first_chunk);
    b.map(|b| u32::from_le_bytes(*b)).ok_or(Errno::EINVAL)
}

fn le64(b: &[u8], at: usize) -> Result<u64> {
    let b = b.get(at..).and_then(<[u8]>::first_chunk);
    b.map(|b| u64::from_le_bytes(*b)).ok_or(Errno::EINVAL)
}

fn array<const N: usize>(b: &[u8], at: usize) -> Result<[u8; N]> {
    let b = b.get(at..).and_then(<[u8]>::first_chunk);
    b.copied().ok_or(Errno::EINVAL)
}

/// The first three parts have the least significant byte first.
fn guid(b: &[u8], at: usize) -> Result<String> {
    let g: [u8; 16] = array(b, at)?;
    let tail = |range: std::ops::Range<usize>| sd_basic::hexdecoct::hexmem(&g[range]);
    let (a, b, c) = (le32(&g, 0)?, le16(&g, 4)?, le16(&g, 6)?);
    Ok(format!(
        "{a:08x}-{b:04x}-{c:04x}-{}-{}",
        tail(8..10),
        tail(10..16)
    ))
}

/// UTF-16 up to its end
fn string(b: &[u8]) -> String {
    let units = b.as_chunks().0.iter().map(|c| u16::from_le_bytes(*c));
    let units: Vec<u16> = units.take_while(|u| *u != 0).collect();
    String::from_utf16_lossy(&units)
}

/// One part of the metadata, which has its size, type, and the type of its value in front.
struct Entry<'a> {
    kind: u16,
    value: u16,
    /// With the header
    all: &'a [u8],
}

impl Entry<'_> {
    fn body(&self) -> &[u8] {
        self.all.get(ENTRY_HEADER..).unwrap_or_default()
    }
}

/// The entries up to the end or to one without a size. `EINVAL` for one that ends behind the buffer, or before its header does.
fn entries(mut b: &[u8]) -> Result<Vec<Entry<'_>>> {
    let mut out = Vec::new();
    while b.len() >= 6 {
        let size = usize::from(le16(b, 0)?);
        if size == 0 {
            break;
        }
        if size < 6 {
            return Err(Errno::EINVAL);
        }
        let (all, rest) = b.split_at_checked(size).ok_or(Errno::EINVAL)?;
        out.push(Entry {
            kind: le16(all, 2)?,
            value: le16(all, 4)?,
            all,
        });
        b = rest;
    }
    Ok(out)
}

/// Something encrypted with AES-CCM.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Wrapped {
    nonce: [u8; NONCE],
    tag: [u8; TAG],
    data: Vec<u8>,
}

impl Wrapped {
    fn parse(b: &[u8]) -> Result<Self> {
        Ok(Self {
            nonce: array(b, 0)?,
            tag: array(b, NONCE)?,
            data: b.get(NONCE + TAG..).ok_or(Errno::EINVAL)?.to_vec(),
        })
    }

    fn open(&self, key: &[u8]) -> Result<Erased> {
        unwrap_key(key, &self.nonce, &self.data, &self.tag)
    }

    /// `EINVAL` if what is inside does not have the size that it claims to have.
    fn open_key(&self, key: &[u8]) -> Result<Erased> {
        let b = self.open(key)?;
        let size = le16(&b, 0)?;
        if usize::from(size) != b.len() {
            log_error!("Unexpected key data size.");
            return Err(Errno::EINVAL);
        }
        let key = b.get(KEY_HEADER..).ok_or(Errno::EINVAL)?;
        Ok(Erased::from(key.to_vec()))
    }
}

/// What a volume master key is encrypted with
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Protection {
    ClearKey,
    Tpm,
    StartupKey,
    TpmPin,
    RecoveryPassphrase,
    SmartCard,
    Passphrase,
    Unknown,
}

impl Protection {
    fn new(n: u16) -> Self {
        match n {
            0x0000 => Self::ClearKey,
            0x0100 => Self::Tpm,
            0x0200 => Self::StartupKey,
            0x0500 => Self::TpmPin,
            0x0800 => Self::RecoveryPassphrase,
            0x1000 => Self::SmartCard,
            0x2000 => Self::Passphrase,
            _ => Self::Unknown,
        }
    }

    fn is_supported(self) -> bool {
        matches!(
            self,
            Self::Passphrase | Self::RecoveryPassphrase | Self::StartupKey | Self::ClearKey
        )
    }
}

/// A volume master key
#[derive(Clone, Debug)]
struct Vmk {
    guid: String,
    protection: Protection,
    salt: [u8; 16],
    /// A key as it is, for [`Protection::ClearKey`]
    clear: Option<Erased>,
    key: Option<Wrapped>,
}

impl Vmk {
    fn parse(entry: &Entry<'_>) -> Result<Self> {
        let b = entry.body();
        let mut vmk = Self {
            guid: guid(b, 0)?,
            protection: Protection::new(le16(b, 26)?),
            salt: [0; 16],
            clear: None,
            key: None,
        };
        let supported = vmk.protection.is_supported();
        let mut name: Option<String> = None;
        for e in entries(&b[VMK_HEADER..])? {
            if e.kind != ENTRY_PROPERTY && supported {
                log_error!(
                    "Unexpected metadata entry type '{}' found when parsing supported Volume Master Key.",
                    e.kind
                );
                return Err(Errno::EINVAL);
            }
            match (e.value, vmk.protection) {
                (VALUE_STRETCH_KEY, _) => vmk.salt = array(e.body(), 4)?,
                (VALUE_ENCRYPTED_KEY, _) => vmk.key = Some(Wrapped::parse(e.body())?),
                (VALUE_KEY, _) => {
                    let key = e.body().get(4..).ok_or(Errno::EINVAL)?;
                    vmk.clear = Some(Erased::from(key.to_vec()));
                }
                (VALUE_STRING, _) => {
                    let s = string(e.body());
                    if name.is_some() && supported {
                        log_error!(
                            "Unexpected string ('{s}') found when parsing supported Volume Master Key."
                        );
                        return Err(Errno::EINVAL);
                    }
                    name = name.or(Some(s));
                }
                (VALUE_RECOVERY_TIME | VALUE_HINT, _)
                | (VALUE_USE_KEY, Protection::StartupKey)
                | (VALUE_TPM_KEY, Protection::Tpm) => {}
                (value, _) if supported => {
                    log_error!(
                        "Unexpected metadata entry value '{value}' found when parsing supported Volume Master Key."
                    );
                    return Err(Errno::EINVAL);
                }
                _ => {}
            }
        }
        Ok(vmk)
    }

    /// The volume master key itself. `EPERM` if the passphrase is not for it.
    fn open(&self, passphrase: &[u8], volume_guid: &str) -> Result<Erased> {
        let wrapped = self.key.as_ref().ok_or(Errno::ENOTSUP);
        let key = match self.protection {
            Protection::ClearKey => self.clear.clone().ok_or(Errno::ENOTSUP)?,
            _ if passphrase.is_empty() => return Err(Errno::EPERM),
            Protection::Passphrase => {
                let once = Hash::Sha256.digest(&[&utf16(passphrase)]);
                stretch(&Hash::Sha256.digest(&[&once]), &self.salt)?
            }
            Protection::RecoveryPassphrase => {
                let key = recovery_key(passphrase).ok_or(Errno::EPERM)?;
                stretch(&Hash::Sha256.digest(&[&key]), &self.salt)?
            }
            Protection::StartupKey => startup_key(passphrase, &self.guid, volume_guid)?,
            other => {
                log_debug!(
                    "The key {} is protected by {other:?}, skipping it.",
                    self.guid
                );
                return Err(Errno::ENOTSUP);
            }
        };
        wrapped?.open_key(&key)
    }
}

/// What a passphrase is hashed as. What is no UTF-8 is taken byte by byte, as signed or unsigned as C has them.
fn utf16(passphrase: &[u8]) -> Erased {
    let mut units: Vec<u16> = Vec::new();
    for chunk in passphrase.utf8_chunks() {
        units.extend(chunk.valid().encode_utf16());
        units.extend(
            chunk
                .invalid()
                .iter()
                .map(|b| *b as std::ffi::c_char as u16),
        );
    }
    let units = units.iter().take_while(|u| **u != 0);
    Erased::from(units.flat_map(|u| u.to_le_bytes()).collect::<Vec<u8>>())
}

/// The key derivation: SHA-256 over and over, about a million times.
fn stretch(initial: &[u8], salt: &[u8; 16]) -> Result<Erased> {
    let mut last = Erased::from(vec![0; 32]);
    for i in 0..0x10_0000u64 {
        let next = Hash::Sha256.digest(&[&last, initial, salt, &i.to_le_bytes()]);
        last.copy_from_slice(&next);
    }
    Ok(last)
}

/// The 48 digits in groups of six, each of which can be divided by 11.
fn recovery_key(passphrase: &[u8]) -> Option<Erased> {
    // Key files end with one.
    let p = passphrase.strip_suffix(b"\n").unwrap_or(passphrase);
    let mut key = Erased::from(vec![0; 16]);
    let groups: Vec<&[u8]> = p.split(|b| *b == b'-').collect();
    if groups.len() != 8 {
        return None;
    }
    for (g, out) in groups.into_iter().zip(key.chunks_mut(2)) {
        if g.len() != 6 || !g.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let n = g.iter().fold(0u32, |n, d| n * 10 + u32::from(d - b'0'));
        let part = n.is_multiple_of(11).then(|| u16::try_from(n / 11).ok())??;
        out.copy_from_slice(&part.to_le_bytes());
    }
    Some(key)
}

/// The key in a `.BEK` file. `EPERM` if it is one for something else, or no such file.
fn startup_key(b: &[u8], vmk_guid: &str, volume_guid: &str) -> Result<Erased> {
    const FILE_HEADER: usize = 48;
    if b.len() < FILE_HEADER + 6 || guid(b, 16)? != vmk_guid {
        return Err(Errno::EPERM);
    }
    let version = le32(b, 4)?;
    if version != 1 {
        log_error!("Unsupported BEK metadata version {version}");
        return Err(Errno::ENOTSUP);
    }
    let size = le32(b, 0)?;
    if size as usize != b.len() {
        log_error!("Unexpected BEK metadata size {size} does not match BEK file length");
        return Err(Errno::EINVAL);
    }
    let b = &b[FILE_HEADER..];
    if (le16(b, 2)?, le16(b, 4)?) != (ENTRY_STARTUP_KEY, VALUE_EXTERNAL_KEY) {
        log_error!("Unexpected metadata entry found when parsing startup key.");
        return Err(Errno::EINVAL);
    }
    for e in entries(b.get(ENTRY_HEADER + 24..).ok_or(Errno::EINVAL)?)? {
        if e.kind != ENTRY_PROPERTY && e.kind != ENTRY_VOLUME_GUID {
            log_error!(
                "Unexpected metadata entry type '{}' found when parsing external key.",
                e.kind
            );
            return Err(Errno::EINVAL);
        }
        match e.value {
            VALUE_KEY => {
                let key = e.body().get(4..).ok_or(Errno::EINVAL)?;
                return Ok(Erased::from(key.to_vec()));
            }
            VALUE_STRING => {}
            VALUE_GUID => {
                let g = guid(e.body(), 0)?;
                if g != volume_guid {
                    log_error!("BEK file GUID '{g}' does not match GUID of the volume.");
                    return Err(Errno::EINVAL);
                }
            }
            value => {
                log_error!(
                    "Unexpected metadata entry value '{value}' found when parsing external key."
                );
                return Err(Errno::EINVAL);
            }
        }
    }
    Err(Errno::EINVAL)
}

/// A piece of the volume as the table has it, in sectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub start: u64,
    pub size: u64,
    /// Where it is on the device, which is also the number of its first sector. `None` for zeros.
    pub from: Option<u64>,
}

pub struct Bitlk {
    pub guid: String,
    pub cipher: CipherSpec,
    /// In bytes
    pub key_size: usize,
    pub sector_size: u32,
    /// In bytes
    volume_size: u64,
    /// Neither being encrypted nor decrypted
    settled: bool,
    kind: String,
    metadata_offsets: [u64; 3],
    volume_header: (u64, u64),
    vmks: Vec<Vmk>,
    fvek: Option<Wrapped>,
    /// Has the hash of the metadata in it
    validation: Wrapped,
    metadata_hash: Vec<u8>,
}

/// The first of the copies whose checksum is right: its number, its offset, the metadata and what comes behind them.
fn read_metadata(device: &Device, offsets: [u64; 3]) -> Option<(usize, Vec<u8>, [u8; VALIDATION])> {
    for (i, offset) in offsets.into_iter().enumerate() {
        let copy = || -> Result<(Vec<u8>, [u8; VALIDATION])> {
            let mut header = [0; HEADERS];
            device.read_at(&mut header, offset)?;
            let size = u64::from(le16(&header, 8)?) << 4;
            if &header[..8] != b"-FVE-FS-" || le16(&header, 10)? != 2 || size > METADATA_SIZE {
                return Err(Errno::EINVAL);
            }
            let mut all = vec![0; size as usize];
            device.read_at(&mut all, offset)?;
            let mut validation = [0; VALIDATION];
            let end = offset.checked_add(size).ok_or(Errno::EINVAL)?;
            device.read_at(&mut validation, end)?;
            if le16(&validation, 0)? < 8 || le16(&validation, 2)? > 2 {
                return Err(Errno::EINVAL);
            }
            if crc32(&all) != le32(&validation, 4)? {
                return Err(Errno::EBADMSG);
            }
            Ok((all, validation))
        };
        match copy() {
            Ok((all, validation)) => return Some((i, all, validation)),
            Err(e) => log_debug!("Copy {i} of the BitLocker metadata cannot be used: {e}"),
        }
    }
    None
}

/// Name, mode, and bits of the key
fn encryption(n: u16) -> Option<(&'static str, usize)> {
    Some(match n {
        0x8000 => ("cbc-elephant", 256),
        0x8001 => ("cbc-elephant", 512),
        0x8002 => ("cbc-eboiv", 128),
        0x8003 => ("cbc-eboiv", 256),
        0x8004 => ("xts-plain64", 256),
        0x8005 => ("xts-plain64", 512),
        _ => return None,
    })
}

impl Bitlk {
    pub fn load(device: &Device) -> Result<Self> {
        let mut boot = [0; 512];
        device.read_at(&mut boot, 0)?;
        let superblock = match &boot[3..11] {
            b"-FVE-FS-" => 160,
            b"MSWIN4.1" => 424,
            _ => return Err(Errno::EINVAL),
        };
        match &boot[..3] {
            [0xeb, 0x58, 0x90] => {}
            [0xeb, 0x52, 0x90] => {
                log_error!("BITLK version 1 is currently not supported.");
                return Err(Errno::ENOTSUP);
            }
            _ => {
                log_error!("Invalid or unknown boot signature for BITLK device.");
                return Err(Errno::EINVAL);
            }
        }
        let sector_size = match le16(&boot, 11)? {
            0 => 512,
            n @ (512 | 4096) => u32::from(n),
            n => {
                log_error!("Unsupported sector size {n}.");
                return Err(Errno::EINVAL);
            }
        };
        let kind = guid(&boot, superblock)?;
        let offset = |b: &[u8], at: usize, i: usize| le64(b, at + 8 * i);
        let at = superblock + 16;
        let offsets = [
            offset(&boot, at, 0)?,
            offset(&boot, at, 1)?,
            offset(&boot, at, 2)?,
        ];

        let Some((i, metadata, validation)) = read_metadata(device, offsets) else {
            log_error!(
                "Failed to read and validate BITLK FVE metadata from {}.",
                device.path()
            );
            return Err(Errno::EINVAL);
        };
        let b = &metadata[..];
        // The copies in use, whatever the boot sector says about the other two
        let metadata_offsets = [offset(b, 32, 0)?, offset(b, 32, 1)?, offset(b, 32, 2)?];
        if offsets[i] != metadata_offsets[i] {
            log_error!(
                "Failed to validate the location of BITLK FVE metadata from {}.",
                device.path()
            );
            return Err(Errno::EINVAL);
        }
        if usize::from(le16(&validation, 0)?) < VALIDATION
            || (
                le16(&validation, 8)?,
                le16(&validation, 10)?,
                le16(&validation, 12)?,
            ) != (80, 0, 5)
        {
            log_error!(
                "Failed to parse BITLK FVE validation metadata from {}.",
                device.path()
            );
            return Err(Errno::EINVAL);
        }
        let Some((mode, bits)) = encryption(le16(b, 100)?) else {
            log_error!("Unknown or unsupported encryption type.");
            return Err(Errno::ENOTSUP);
        };
        let mut volume = Self {
            guid: guid(b, 80)?,
            cipher: CipherSpec::new("aes", mode),
            key_size: bits / 8,
            sector_size,
            volume_size: le64(b, 16)?,
            settled: (le16(b, 12)?, le16(b, 14)?) == (STATE_NORMAL, STATE_NORMAL),
            kind,
            metadata_offsets,
            volume_header: (0, 0),
            vmks: Vec::new(),
            fvek: None,
            validation: Wrapped::parse(&validation[16..])?,
            metadata_hash: Hash::Sha256.digest(&[b]),
        };
        let size = le32(b, BLOCK_HEADER)? as usize;
        let end = BLOCK_HEADER.checked_add(size).ok_or(Errno::EINVAL)?;
        if size < HEADERS - BLOCK_HEADER + 4 || size as u64 > METADATA_SIZE {
            return Err(Errno::EINVAL);
        }
        let Some(all) = b.get(HEADERS..end) else {
            log_error!(
                "Failed to check BITLK metadata entries previously read from {}.",
                device.path()
            );
            return Err(Errno::EINVAL);
        };
        for e in entries(all)? {
            match e.kind {
                ENTRY_VMK => volume.vmks.push(Vmk::parse(&e)?),
                ENTRY_FVEK if volume.fvek.is_none() => {
                    volume.fvek = Some(Wrapped::parse(e.body())?)
                }
                ENTRY_VOLUME_HEADER => {
                    volume.volume_header = (le64(e.body(), 0)?, le64(e.body(), 8)?);
                }
                _ => {}
            }
        }
        Ok(volume)
    }

    /// In sectors. What is before it comes from somewhere else.
    pub fn data_offset(&self) -> u64 {
        self.volume_header.1 / SECTOR_SIZE
    }

    /// The key of the volume. An empty passphrase is none, for a volume whose protection is suspended. `EPERM` if it is the wrong one.
    pub fn volume_key(&self, passphrase: &[u8]) -> Result<Erased> {
        let mut result = Errno::ENOTSUP;
        for vmk in &self.vmks {
            let master = match vmk.open(passphrase, &self.guid) {
                Ok(key) => key,
                Err(e) => {
                    if e != Errno::ENOTSUP {
                        result = e;
                    }
                    continue;
                }
            };
            self.check_metadata(&master)?;
            let fvek = self.fvek.as_ref().ok_or(Errno::EINVAL)?;
            let key = fvek.open_key(&master)?;
            if self.cipher.mode == "cbc-elephant" && self.key_size == 32 {
                // Both keys have 128 bits, each at the beginning of 32 bytes.
                let (first, second) = (key.get(..16), key.get(32..48));
                let both = [first.ok_or(Errno::EINVAL)?, second.ok_or(Errno::EINVAL)?];
                return Ok(Erased::from(both.concat()));
            }
            return Ok(key);
        }
        Err(result)
    }

    /// Whether nobody without the key has changed them.
    fn check_metadata(&self, master: &[u8]) -> Result {
        let b = self.validation.open(master)?;
        if (le16(&b, 2)?, le16(&b, 4)?, le16(&b, 8)?) != (0, 1, 0x2005) {
            return Err(Errno::ENOTSUP);
        }
        if !same_secret(&array::<32>(&b, 12)?, &self.metadata_hash) {
            log_debug!("The metadata are not those that the volume master key belongs to.");
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    pub fn check_activation(&self) -> Result {
        if !self.settled {
            log_error!("This BITLK device is in an unsupported state and cannot be activated.");
            return Err(Errno::ENOTSUP);
        }
        if self.kind != GUID_NORMAL {
            let kind = if self.kind == GUID_ENCRYPT_ON_WRITE {
                "encrypt-on-write"
            } else {
                "unknown"
            };
            log_error!("BITLK devices with type '{kind}' cannot be activated.");
            return Err(Errno::ENOTSUP);
        }
        Ok(())
    }

    /// How a volume of so many sectors is put together. It begins with the file system's header, which is kept somewhere else. That place
    /// reads as zeros, and so do the metadata.
    pub fn segments(&self, device_size: u64) -> Result<Vec<Segment>> {
        if device_size * SECTOR_SIZE != self.volume_size {
            log_notice!(
                "WARNING: BitLocker volume size {} does not match the underlying device size {}",
                self.volume_size,
                device_size * SECTOR_SIZE
            );
        }
        let (header, header_size) = self.volume_header;
        let (header, header_size) = (header / SECTOR_SIZE, header_size / SECTOR_SIZE);
        let zeros = |start, size| Segment {
            start,
            size,
            from: None,
        };
        let metadata = self
            .metadata_offsets
            .map(|o| zeros(o / SECTOR_SIZE, METADATA_SIZE / SECTOR_SIZE));
        let mut fixed = vec![Segment {
            start: 0,
            size: header_size,
            from: Some(header),
        }];
        fixed.extend(metadata);
        fixed.push(zeros(header, header_size));
        fixed.sort_by_key(|s| s.start);

        let mut out: Vec<Segment> = Vec::new();
        let mut end = 0;
        for s in fixed {
            let next = s.start.checked_add(s.size);
            let next = next.filter(|n| *n <= device_size && s.size > 0 && s.start >= end);
            let Some(next) = next.filter(|_| s.from.is_none_or(|f| f < device_size)) else {
                log_debug!("The parts of the BitLocker volume are not where they can be.");
                return Err(Errno::EINVAL);
            };
            if s.start > end {
                out.push(Segment {
                    start: end,
                    size: s.start - end,
                    from: Some(end),
                });
            }
            out.push(s);
            end = next;
        }
        if end >= device_size {
            log_debug!("The parts of the BitLocker volume leave no room for data at its end.");
            return Err(Errno::EINVAL);
        }
        out.push(Segment {
            start: end,
            size: device_size - end,
            from: Some(end),
        });
        Ok(out)
    }
}

#[cfg(test)]
#[path = "tests/bitlk.rs"]
mod tests;
