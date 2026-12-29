//! dm-verity: the superblock, the tree of hashes, and what activating a volume takes.
//!
//! A translation of libcryptsetup's `lib/verity/verity.c`, `verity_hash.c` and the part of `verity_fec.c` that calculates sizes. All three
//! are LGPL-2.1-or-later: Copyright (C) 2012-2026 Red Hat, Inc., Copyright (C) 2015 Google, Inc.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::rc::Rc;

use nix::fcntl::OFlag;
use sd_basic::errno::errno_of;
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::memory_util::page_size;
use sd_basic::{Errno, Result, log_debug, log_error};

use crate::device::{Device, SECTOR_SIZE, read_exact_at};
use crate::hash::Hash;
use crate::table::{VerityFec, VerityTable};

const SIGNATURE: &[u8; 8] = b"verity\0\0";
const SUPERBLOCK: usize = 512;
const MAX_HASH_TYPE: u32 = 1;
const MAX_LEVELS: u32 = 63;
const MAX_SALT: usize = 256;

const FEC_RSM: u32 = 255;
const FEC_MIN_RSN: u32 = 231;
const FEC_MAX_RSN: u32 = 253;

/// Where the parity data of the error correction is.
pub struct Fec {
    pub device: Rc<Device>,
    /// In bytes
    pub area_offset: u64,
    pub roots: u32,
}

/// `struct crypt_params_verity`
pub struct Verity {
    pub hash_name: String,
    pub hash_type: u32,
    pub data_block_size: u32,
    pub hash_block_size: u32,
    /// In blocks
    pub data_blocks: u64,
    pub salt: Vec<u8>,
    pub uuid: Option<String>,
    /// In bytes. The superblock is here, if there is one.
    pub hash_area_offset: u64,
    pub has_superblock: bool,
    pub fec: Option<Fec>,
}

pub fn block_size_is_valid(size: u32) -> bool {
    (512..=512 * 1024).contains(&size) && size.is_power_of_two()
}

pub fn format_uuid(bytes: [u8; 16]) -> String {
    Id128 { bytes }.to_uuid_string()
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(std::array::from_fn(|i| b[at + i]))
}

impl Verity {
    pub fn read_superblock(device: &Device, offset: u64) -> Result<Self> {
        if !offset.is_multiple_of(SECTOR_SIZE) {
            log_error!("Unsupported VERITY hash offset.");
            return Err(Errno::EINVAL);
        }
        let mut sb = [0; SUPERBLOCK];
        device.read_at(&mut sb, offset)?;
        Self::parse_superblock(&sb, offset)
    }

    /// `struct verity_sb`, <https://gitlab.com/cryptsetup/cryptsetup/wikis/DMVerity#verity-superblock-format>
    pub fn parse_superblock(sb: &[u8; SUPERBLOCK], offset: u64) -> Result<Self> {
        if sb[..8] != SIGNATURE[..] {
            log_debug!("No VERITY signature detected.");
            return Err(Errno::EINVAL);
        }
        let version = le32(sb, 8);
        if version != 1 {
            log_error!("Unsupported VERITY version {version}.");
            return Err(Errno::EINVAL);
        }
        let hash_type = le32(sb, 12);
        if hash_type > MAX_HASH_TYPE {
            log_error!("Unsupported VERITY hash type {hash_type}.");
            return Err(Errno::EINVAL);
        }
        let (data_block_size, hash_block_size) = (le32(sb, 64), le32(sb, 68));
        if !block_size_is_valid(data_block_size) || !block_size_is_valid(hash_block_size) {
            log_error!("Unsupported VERITY block size.");
            return Err(Errno::EINVAL);
        }
        let name = &sb[32..64];
        let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
        let hash_name = String::from_utf8_lossy(name).into_owned();
        // The kernel takes what comes between spaces for a parameter of its own.
        if Hash::from_name(&hash_name).is_none() {
            log_error!("Hash algorithm {hash_name} not supported.");
            return Err(Errno::EINVAL);
        }
        let salt_size = usize::from(u16::from_le_bytes([sb[80], sb[81]]));
        if salt_size > MAX_SALT {
            log_error!("VERITY header corrupted.");
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            hash_name,
            hash_type,
            data_block_size,
            hash_block_size,
            data_blocks: u64::from_le_bytes(std::array::from_fn(|i| sb[72 + i])),
            salt: sb[88..88 + salt_size].to_vec(),
            uuid: Some(format_uuid(std::array::from_fn(|i| sb[16 + i]))),
            hash_area_offset: offset,
            has_superblock: true,
            fec: None,
        })
    }

    fn superblock(&self, device: &Device) -> Result<[u8; SUPERBLOCK]> {
        let uuid = self
            .uuid
            .as_deref()
            .and_then(|u| sd_id128_from_string(u).ok());
        let Some(uuid) = uuid else {
            log_error!(
                "Wrong VERITY UUID format provided on device {}.",
                device.path()
            );
            return Err(Errno::EINVAL);
        };
        // The kernel always uses lower case.
        let name = self.hash_name.to_ascii_lowercase();
        if name.len() >= 32 || self.salt.len() > MAX_SALT {
            return Err(Errno::EINVAL);
        }
        let mut sb = [0; SUPERBLOCK];
        sb[..8].copy_from_slice(SIGNATURE);
        sb[8..12].copy_from_slice(&1u32.to_le_bytes());
        sb[12..16].copy_from_slice(&self.hash_type.to_le_bytes());
        sb[16..32].copy_from_slice(&uuid.bytes);
        sb[32..32 + name.len()].copy_from_slice(name.as_bytes());
        sb[64..68].copy_from_slice(&self.data_block_size.to_le_bytes());
        sb[68..72].copy_from_slice(&self.hash_block_size.to_le_bytes());
        sb[72..80].copy_from_slice(&self.data_blocks.to_le_bytes());
        sb[80..82].copy_from_slice(&(self.salt.len() as u16).to_le_bytes());
        sb[88..88 + self.salt.len()].copy_from_slice(&self.salt);
        Ok(sb)
    }

    pub fn write_superblock(&self, device: &Device) -> Result {
        device
            .write_at(&self.superblock(device)?, self.hash_area_offset)
            .map_err(|_e| {
                log_error!(
                    "Error during update of verity header on device {}.",
                    device.path()
                );
                Errno::EIO
            })
    }

    pub fn hash(&self) -> Option<Hash> {
        Hash::from_name(&self.hash_name)
    }

    /// At which block the hashes begin
    pub fn hash_start(&self) -> u64 {
        let size = u64::from(self.hash_block_size);
        if self.has_superblock {
            (self.hash_area_offset + SUPERBLOCK as u64).div_ceil(size)
        } else {
            self.hash_area_offset / size
        }
    }

    fn fec_is_valid(&self, fec: &Fec) -> bool {
        if self.data_block_size != self.hash_block_size {
            log_error!("Block sizes must match for FEC.");
            return false;
        }
        if !(FEC_RSM - FEC_MAX_RSN..=FEC_RSM - FEC_MIN_RSN).contains(&fec.roots) {
            log_error!("Invalid number of parity bytes.");
            return false;
        }
        true
    }

    /// How many blocks can be corrected: the data, the hashes, and whatever follows them on their device, up to the parity data if
    /// that is there as well. 0, which the kernel refuses, if it cannot be done.
    fn fec_blocks(&self, fec: &Fec, hash_device: &Device) -> Result<u64> {
        if !self.fec_is_valid(fec) {
            return Ok(0);
        }
        let area = if hash_device.is_same(&fec.device) {
            fec.area_offset
        } else {
            hash_device.size()?
        };
        let hashes = match area / u64::from(self.data_block_size) {
            0 => 0,
            n => n.checked_sub(self.hash_start()).ok_or(Errno::EINVAL)?,
        };
        hashes.checked_add(self.data_blocks).ok_or(Errno::EINVAL)
    }

    pub fn table(
        &self,
        data: &Device,
        hashes: &Device,
        root_hash: &[u8],
        signature: Option<String>,
        flags: u32,
    ) -> Result<VerityTable> {
        let fec = match &self.fec {
            None => None,
            Some(f) => Some(VerityFec {
                device: f.device.number()?,
                blocks: self.fec_blocks(f, hashes)?,
                start: f.area_offset / u64::from(self.data_block_size),
                roots: f.roots,
            }),
        };
        Ok(VerityTable {
            hash_type: self.hash_type,
            data_device: data.number()?,
            hash_device: hashes.number()?,
            data_block_size: self.data_block_size,
            hash_block_size: self.hash_block_size,
            data_blocks: self.data_blocks,
            hash_start: self.hash_start(),
            algorithm: self.hash_name.clone(),
            root_hash: root_hash.to_vec(),
            salt: self.salt.clone(),
            flags,
            fec,
            signature,
        })
    }
}

/// Where the levels of the tree are, the lowest one first: the number of the first block, and how many there are. The highest level
/// comes first on the disk. Also returns the block behind the last one.
pub fn hash_levels(
    hash_block_size: usize,
    digest_size: usize,
    data_blocks: u64,
    start: u64,
) -> Result<(Vec<(u64, u64)>, u64)> {
    let bits = hash_block_size
        .checked_div(digest_size)
        .and_then(usize::checked_ilog2)
        .filter(|b| *b > 0)
        .ok_or(Errno::EINVAL)?;
    let last = data_blocks.checked_sub(1).ok_or(Errno::EINVAL)?;
    let mut levels = 0;
    while bits * levels < 64 && last >> (bits * levels) != 0 {
        levels += 1;
    }
    if levels > MAX_LEVELS {
        return Err(Errno::EINVAL);
    }
    let mut position = start;
    let mut out = Vec::new();
    for i in (0..levels).rev() {
        let shift = (i + 1) * bits;
        if shift > 63 {
            return Err(Errno::EINVAL);
        }
        let blocks = data_blocks.div_ceil(1 << shift);
        out.push((position, blocks));
        position = position.checked_add(blocks).ok_or(Errno::EINVAL)?;
    }
    out.reverse();
    Ok((out, position))
}

struct Hasher<'a> {
    hash: Hash,
    hash_type: u32,
    salt: &'a [u8],
}

impl Hasher<'_> {
    /// Chrome OS has the salt at the end, everybody else at the beginning.
    fn block(&self, data: &[u8]) -> Vec<u8> {
        if self.hash_type == 0 {
            self.hash.digest(&[data, self.salt])
        } else {
            self.hash.digest(&[self.salt, data])
        }
    }
}

/// Reads blocks one after the other, many at a time.
struct Blocks<'a> {
    device: &'a File,
    offset: u64,
    left: u64,
    block_size: usize,
    buffer: Vec<u8>,
    used: usize,
}

impl<'a> Blocks<'a> {
    fn new(device: &'a File, first: u64, count: u64, block_size: usize) -> Result<Self> {
        Ok(Self {
            device,
            offset: first
                .checked_mul(block_size as u64)
                .ok_or(Errno::EOVERFLOW)?,
            left: count,
            block_size,
            buffer: Vec::new(),
            used: 0,
        })
    }

    fn next(&mut self) -> Result<Option<&[u8]>> {
        if self.used == self.buffer.len() {
            let n = self.left.min((1 << 20) / self.block_size as u64);
            if n == 0 {
                return Ok(None);
            }
            self.buffer.resize(n as usize * self.block_size, 0);
            read_exact_at(self.device.as_fd(), &mut self.buffer, self.offset)?;
            self.offset += self.buffer.len() as u64;
            self.left -= n;
            self.used = 0;
        }
        let block = &self.buffer[self.used..self.used + self.block_size];
        self.used += self.block_size;
        Ok(Some(block))
    }
}

/// Writes one level: the hashes of all blocks of the input, filled up with zeros.
fn write_level(
    h: &Hasher<'_>,
    input: &mut Blocks<'_>,
    output: &File,
    first_block: u64,
    hash_block_size: usize,
) -> Result {
    let digest_size = h.hash.size();
    let per_block = 1usize << (hash_block_size / digest_size).ilog2();
    let slot = if h.hash_type == 0 {
        digest_size
    } else {
        digest_size.next_power_of_two()
    };
    let start = first_block
        .checked_mul(hash_block_size as u64)
        .ok_or(Errno::EOVERFLOW)?;
    let mut out = BufWriter::with_capacity(1 << 20, output);
    out.seek(SeekFrom::Start(start)).map_err(|e| errno_of(&e))?;
    let mut block = vec![0u8; hash_block_size];
    loop {
        block.fill(0);
        let mut n = 0;
        while n < per_block
            && let Some(data) = input.next()?
        {
            let digest = h.block(data);
            block[n * slot..][..digest.len()].copy_from_slice(&digest);
            n += 1;
        }
        if n == 0 {
            break;
        }
        out.write_all(&block).map_err(|e| errno_of(&e))?;
    }
    out.flush().map_err(|e| errno_of(&e))
}

impl Verity {
    /// `VERITY_create()`: writes the hashes of the data device, and returns the root hash.
    pub fn create_hashes(&self, data: &Device, hashes: &Device) -> Result<Vec<u8>> {
        let hash = self.hash().ok_or(Errno::EINVAL)?;
        if self.salt.len() > MAX_SALT {
            return Err(Errno::EINVAL);
        }
        if self.data_block_size as usize > page_size() {
            log_error!(
                "The kernel can only use such a volume if its blocks are not larger than a page, which has {} bytes.",
                page_size()
            );
        }
        let (data_block, hash_block) =
            (self.data_block_size as usize, self.hash_block_size as usize);
        let (levels, end) =
            hash_levels(hash_block, hash.size(), self.data_blocks, self.hash_start()).inspect_err(
                |_e| {
                    log_error!("Hash area overflow.");
                },
            )?;
        let needed = end
            .checked_mul(hash_block as u64)
            .and_then(|end| end.checked_sub(self.hash_area_offset))
            .ok_or_else(|| {
                log_error!("Device offset overflow.");
                Errno::EINVAL
            })?;
        // A file grows as needed.
        if hashes.is_block() && hashes.size()? < needed + self.hash_area_offset {
            log_error!("Device {} is too small.", hashes.path());
            return Err(Errno::EINVAL);
        }
        self.write_tree(hash, data, hashes, &levels, data_block, hash_block)
            .inspect_err(|_e| {
                log_error!("Input/output error while creating hash area.");
            })
    }

    fn write_tree(
        &self,
        hash: Hash,
        data: &Device,
        hashes: &Device,
        levels: &[(u64, u64)],
        data_block: usize,
        hash_block: usize,
    ) -> Result<Vec<u8>> {
        let h = Hasher {
            hash,
            hash_type: self.hash_type,
            salt: &self.salt,
        };
        let data = File::from(data.open(OFlag::O_RDONLY)?);
        let hashes = File::from(hashes.open(OFlag::O_RDWR)?);
        let mut input = Blocks::new(&data, 0, self.data_blocks, data_block)?;
        for (first, count) in levels {
            write_level(&h, &mut input, &hashes, *first, hash_block)?;
            input = Blocks::new(&hashes, *first, *count, hash_block)?;
        }
        // One block is left: that of the highest level, or the only one there is.
        let root = input.next()?.map(|b| h.block(b)).ok_or(Errno::EINVAL)?;
        hashes.sync_all().map_err(|e| errno_of(&e))?;
        Ok(root)
    }
}

#[cfg(test)]
#[path = "tests/verity.rs"]
mod tests;
