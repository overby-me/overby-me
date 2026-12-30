//! dm-integrity: the superblock, which only the kernel writes, and the parameters of the target.
//!
//! A translation of libcryptsetup's `lib/integrity/integrity.c`, LGPL-2.1-or-later: Copyright (C) 2016-2026 Milan Broz

use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug, log_error};

use crate::device::{Device, SECTOR_SIZE};
use crate::dm::{Dm, Info, Remove, TableFlags, node};
use crate::hash::Hash;
use crate::params::*;
use crate::table::{IntegrityAlgorithm, IntegrityTable, linear};

const MAGIC: &[u8; 8] = b"integrt\0";
const MAX_VERSION: u8 = 7;

const FLAG_RECALCULATING: u32 = 1 << 1;
const FLAG_INLINE: u32 = 1 << 5;
/// Once a volume was opened with `allow_discards_keyed` the kernel does not take the older option for it.
const FLAG_KEYED_DISCARDS: u32 = 1 << 6;

const SUPERBLOCK: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Superblock {
    pub tag_size: u16,
    /// Of the volume, without the tags
    pub data_sectors: u64,
    pub flags: u32,
    pub sector_size: u32,
}

impl Superblock {
    /// `EINVAL` if there is none, or a newer one.
    pub fn parse(b: &[u8; SUPERBLOCK], device: &str) -> Result<Self> {
        if b[..8] != MAGIC[..] {
            log_debug!("No kernel dm-integrity metadata detected.");
            return Err(Errno::EINVAL);
        }
        let version = b[8];
        if version == 0 || version > MAX_VERSION {
            log_error!(
                "Incompatible kernel dm-integrity metadata (version {version}) detected on {device}."
            );
            return Err(Errno::EINVAL);
        }
        let shift = u32::from(b[28]);
        if shift + 9 >= 32 {
            log_debug!("The sector size of dm-integrity is out of range.");
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            tag_size: u16::from_le_bytes([b[10], b[11]]),
            data_sectors: u64::from_le_bytes(std::array::from_fn(|i| b[16 + i])),
            flags: u32::from_le_bytes(std::array::from_fn(|i| b[24 + i])),
            sector_size: 512 << shift,
        })
    }

    /// `offset` in sectors
    pub fn read(device: &Device, offset: u64) -> Result<Self> {
        log_debug!("Reading kernel dm-integrity metadata on {}.", device.path());
        let mut b = [0; SUPERBLOCK];
        device
            .read_at(&mut b, offset * SECTOR_SIZE)
            .map_err(|_e| Errno::EINVAL)?;
        Self::parse(&b, device.path())
    }
}

/// `INTEGRITY_key_size()`: 0 for algorithms without a key, `EINVAL` for unknown ones.
pub fn key_size(integrity: &str, required: Option<u32>) -> Result<u32> {
    let size = match integrity {
        "aead" | "poly1305" | "none" => 0,
        "hmac(sha1)" => required.unwrap_or(20),
        "hmac(sha256)" => required.unwrap_or(32),
        "hmac(sha512)" => required.unwrap_or(64),
        _ => return Err(Errno::EINVAL),
    };
    if required.is_some_and(|r| r != size) {
        return Err(Errno::EINVAL);
    }
    Ok(size)
}

/// `INTEGRITY_hash_tag_size()`, 0 if it is not known.
pub fn hash_tag_size(integrity: &str) -> u32 {
    let inner = integrity
        .strip_prefix("hmac(")
        .and_then(|s| s.strip_suffix(')'));
    match integrity {
        "crc32" | "crc32c" => 4,
        "xxhash64" => 8,
        _ => Hash::from_name(inner.unwrap_or(integrity)).map_or(0, |h| h.size() as u32),
    }
}

/// `INTEGRITY_tag_size()`: what dm-crypt stores for each sector, the vector if it is random and the tag.
pub fn tag_size(integrity: Option<&str>, cipher: &str, cipher_mode: &str) -> u32 {
    let vector = match cipher_mode {
        "xts-random" | "ctr-random" => 16,
        "gcm-random" => 12,
        "ccm-random" => 8,
        "random" if cipher == "aegis256" => 32,
        "random" => 16,
        _ => 0,
    };
    match integrity {
        None | Some("none") => vector,
        Some("aead" | "cmac(aes)") => vector + 16,
        Some("poly1305") => 16 + if vector > 0 { 12 } else { 0 },
        Some("hmac(sha1)") => vector + 20,
        Some("hmac(sha256)") => vector + 32,
        Some("hmac(sha512)") => vector + 64,
        Some(_) => vector,
    }
}

/// `struct crypt_params_integrity`, as far as systemd sets it
#[derive(Clone, Debug, Default)]
pub struct Integrity {
    /// `hmac(sha256)`, or `None` if dm-crypt makes the tags
    pub algorithm: Option<String>,
    pub tag_size: u32,
    pub sector_size: u32,
    pub journal_watermark: u32,
    pub journal_commit_time: u32,
}

/// Something on which dm-integrity is stacked: where it begins, in sectors.
pub struct Below<'a> {
    pub device: &'a Device,
    pub offset: u64,
}

impl Integrity {
    /// The table, and how many sectors the volume has.
    pub fn table(
        &self,
        below: &Below<'_>,
        key: &[u8],
        sb: Option<&Superblock>,
        mut flags: u32,
    ) -> Result<IntegrityTable> {
        if let Some(sb) = sb {
            // The kernel does not go on with it by itself.
            if sb.flags & FLAG_RECALCULATING != 0 {
                flags |= CRYPT_ACTIVATE_RECALCULATE;
            }
            if sb.flags & FLAG_INLINE != 0 {
                flags |= CRYPT_ACTIVATE_NO_JOURNAL | CRYPT_ACTIVATE_INLINE_MODE;
            }
        }
        Ok(IntegrityTable {
            device: below.device.number()?,
            offset: below.offset,
            tag_size: self.tag_size,
            flags,
            journal_sectors: 0,
            journal_watermark: self.journal_watermark,
            journal_commit_time: self.journal_commit_time,
            interleave_sectors: 0,
            sector_size: self.sector_size,
            buffer_sectors: 0,
            fix_padding: true,
            fix_hmac: self.algorithm.is_some(),
            keyed_discards: sb.is_some_and(|sb| sb.flags & FLAG_KEYED_DISCARDS != 0),
            internal_hash: self.algorithm.as_ref().map(|name| IntegrityAlgorithm {
                name: name.clone(),
                key: Erased::from(key.to_vec()),
            }),
            meta_device: None,
        })
    }

    /// `INTEGRITY_format()`: the kernel makes a superblock when it activates a volume that has none. `size` is that of the
    /// device below in sectors, if not all of it is to be used.
    pub fn format(&self, dm: &Dm, below: &Below<'_>, size: Option<u64>) -> Result {
        let id = sd_basic::id128::sd_id128_randomize().to_uuid_string();
        let private = TableFlags {
            private: true,
            ..TableFlags::default()
        };
        let reduced = format!("temporary-cryptsetup-reduced-{id}");
        let on_part;
        let below = match size {
            None => below,
            Some(size) => {
                let usable = below.device.usable(false, below.offset, Some(size))?;
                let target = linear(usable.size, &below.device.number()?, below.offset);
                dm.create(
                    &reduced,
                    &format!("CRYPT-SUBDEV-{reduced}"),
                    &[target],
                    private,
                )?;
                on_part = Device::new(&node(&reduced));
                &Below {
                    device: on_part.as_deref().map_err(|e| *e)?,
                    offset: 0,
                }
            }
        };
        let r = self.format_whole(dm, below, &id, private);
        if size.is_some() {
            let how = Remove {
                force: true,
                deferred: false,
            };
            let _ = dm.remove(&reduced, how);
        }
        r
    }

    fn format_whole(&self, dm: &Dm, below: &Below<'_>, id: &str, private: TableFlags) -> Result {
        // An old superblock would be taken for ours.
        below.device.zero(below.offset * SECTOR_SIZE, 4096)?;
        let name = format!("temporary-cryptsetup-{id}");
        let table = self.table(below, &[], None, 0)?;
        below.device.usable(true, below.offset, None)?;
        dm.create(
            &name,
            &format!("CRYPT-INTEGRITY-{name}"),
            &[table.target(8)],
            private,
        )?;
        dm.remove(
            &name,
            Remove {
                force: true,
                deferred: false,
            },
        )
    }
}

/// How many sectors do not have the right tag, from the status of the volume.
pub fn failures(info: &Info) -> Option<u64> {
    let t = info.targets.first().filter(|t| t.kind == "integrity")?;
    t.text()?.split_ascii_whitespace().next()?.parse().ok()
}

#[cfg(test)]
#[path = "tests/integrity.rs"]
mod tests;
