//! `src/import/qcow2-util.c`: unpacks images of QEMU's format.
//!
//! systemd-importd runs this over images it has just downloaded, so every number in them is hostile.

use std::os::fd::BorrowedFd;

use nix::sys::uio::pread;
use nix::unistd::ftruncate;
use sd_basic::copy::reflink_range;
use sd_basic::io_util::pwrite_full;
use sd_basic::{Errno, Result};
use sd_shared::compressor::decompress_zlib_raw;

const QCOW2_MAGIC: u32 = 0x5146_49fb;

const QCOW2_COPIED: u64 = 1 << 63;
const QCOW2_COMPRESSED: u64 = 1 << 62;
const QCOW2_ZERO: u64 = 1 << 0;

/// Version 2 ends before `incompatible_features`, but C reads as much for both.
const HEADER_SIZE: usize = 104;

fn be32(b: &[u8], offset: usize) -> u32 {
    b[offset..]
        .first_chunk()
        .copied()
        .map_or(0, u32::from_be_bytes)
}

fn be64(b: &[u8], offset: usize) -> u64 {
    b[offset..]
        .first_chunk()
        .copied()
        .map_or(0, u64::from_be_bytes)
}

struct Header {
    magic: u32,
    version: u32,
    cluster_bits: u32,
    size: u64,
    crypt_method: u32,
    l1_size: u32,
    l1_table_offset: u64,
    incompatible_features: u64,
    header_length: u32,
}

impl Header {
    fn new(b: &[u8; HEADER_SIZE]) -> Self {
        Self {
            magic: be32(b, 0),
            version: be32(b, 4),
            cluster_bits: be32(b, 20),
            size: be64(b, 24),
            crypt_method: be32(b, 32),
            l1_size: be32(b, 36),
            l1_table_offset: be64(b, 40),
            incompatible_features: be64(b, 72),
            header_length: be32(b, 100),
        }
    }

    fn verify(&self) -> Result {
        if self.magic != QCOW2_MAGIC {
            return Err(Errno::EBADMSG);
        }
        if !matches!(self.version, 2 | 3) {
            return Err(Errno::EOPNOTSUPP);
        }
        if self.crypt_method != 0 {
            return Err(Errno::EOPNOTSUPP);
        }
        // 512 bytes to 2 MiB
        if !(9..=21).contains(&self.cluster_bits) {
            return Err(Errno::EBADMSG);
        }
        if !self.size.is_multiple_of(self.cluster_size()) {
            return Err(Errno::EBADMSG);
        }
        if self.l1_size > 32 * 1024 * 1024 {
            return Err(Errno::EBADMSG);
        }
        if self.version == 3 {
            if self.incompatible_features != 0 {
                return Err(Errno::EOPNOTSUPP);
            }
            if (self.header_length as usize) < HEADER_SIZE {
                return Err(Errno::EBADMSG);
            }
        }
        Ok(())
    }

    fn cluster_size(&self) -> u64 {
        1 << self.cluster_bits
    }

    /// Entries of 8 bytes in a cluster.
    fn l2_bits(&self) -> u32 {
        self.cluster_bits - 3
    }
}

fn pread_exact(fd: BorrowedFd, buffer: &mut [u8], offset: u64) -> Result {
    if pread(fd, buffer, offset as libc::off_t)? == buffer.len() {
        Ok(())
    } else {
        Err(Errno::EIO)
    }
}

/// Where an entry of a table points to.
enum Location {
    Hole,
    Plain(u64),
    Compressed { offset: u64, size: u64 },
}

fn normalize_offset(header: &Header, q: u64, allow_compressed: bool) -> Result<Location> {
    if q & QCOW2_COMPRESSED != 0 {
        if !allow_compressed {
            return Err(Errno::EOPNOTSUPP);
        }
        let csize_shift = 64 - 2 - (header.cluster_bits - 8);
        let csize_mask = (1u64 << (header.cluster_bits - 8)) - 1;
        let size = (((q >> csize_shift) & csize_mask) + 1) * 512 - (q & 511);
        let offset = q & ((1 << csize_shift) - 1);
        return Ok(if offset > 0 {
            Location::Compressed { offset, size }
        } else {
            Location::Hole
        });
    }
    // No distinction between blocks of zeroes and holes.
    let offset = q & !QCOW2_COPIED;
    Ok(if q & QCOW2_ZERO != 0 || offset == 0 {
        Location::Hole
    } else {
        Location::Plain(offset)
    })
}

fn copy_cluster(
    sfd: BorrowedFd,
    soffset: u64,
    dfd: BorrowedFd,
    doffset: u64,
    buffer: &mut [u8],
) -> Result {
    if reflink_range(sfd, soffset, dfd, doffset, buffer.len() as u64).is_ok() {
        return Ok(());
    }
    pread_exact(sfd, buffer, soffset)?;
    pwrite_full(dfd, buffer, doffset)
}

fn decompress_cluster(
    sfd: BorrowedFd,
    (soffset, compressed_size): (u64, u64),
    dfd: BorrowedFd,
    doffset: u64,
    compressed: &mut Vec<u8>,
    cluster: &mut [u8],
) -> Result {
    compressed.clear();
    compressed.resize(compressed_size as usize, 0);
    pread_exact(sfd, compressed, soffset)?;
    decompress_zlib_raw(compressed, cluster, -12)?;
    pwrite_full(dfd, cluster, doffset)
}

pub fn qcow2_convert(qcow2_fd: BorrowedFd, raw_fd: BorrowedFd) -> Result {
    let mut buffer = [0; HEADER_SIZE];
    pread_exact(qcow2_fd, &mut buffer, 0)?;
    let header = Header::new(&buffer);
    header.verify()?;

    let mut l1_table = vec![0; header.l1_size as usize * 8];
    let mut l2_table = vec![0; header.cluster_size() as usize];
    let mut compressed = Vec::new();
    let mut cluster = vec![0; header.cluster_size() as usize];

    // Holes are not written, so nothing may be left of an older file.
    ftruncate(raw_fd, 0)?;
    ftruncate(raw_fd, header.size as libc::off_t)?;

    pread_exact(qcow2_fd, &mut l1_table, header.l1_table_offset)?;

    for (i, entry) in l1_table.as_chunks().0.iter().enumerate() {
        let l2_begin = match normalize_offset(&header, u64::from_be_bytes(*entry), false)? {
            Location::Plain(offset) => offset,
            _ => continue,
        };
        pread_exact(qcow2_fd, &mut l2_table, l2_begin)?;

        for (j, entry) in l2_table.as_chunks().0.iter().enumerate() {
            let p = (((i as u64) << header.l2_bits()) + j as u64) << header.cluster_bits;
            match normalize_offset(&header, u64::from_be_bytes(*entry), true)? {
                Location::Hole => {}
                Location::Plain(offset) => {
                    copy_cluster(qcow2_fd, offset, raw_fd, p, &mut cluster)?;
                }
                Location::Compressed { offset, size } => decompress_cluster(
                    qcow2_fd,
                    (offset, size),
                    raw_fd,
                    p,
                    &mut compressed,
                    &mut cluster,
                )?,
            }
        }
    }
    Ok(())
}

pub fn qcow2_detect(fd: BorrowedFd) -> Result<bool> {
    let mut id = [0; 4];
    pread_exact(fd, &mut id, 0)?;
    Ok(u32::from_be_bytes(id) == QCOW2_MAGIC)
}

#[cfg(test)]
#[path = "tests/qcow2_util.rs"]
mod tests;
