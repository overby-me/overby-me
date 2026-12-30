//! The two copies of a LUKS2 header on a device: the binary part of section 2.1 with the JSON behind it.
//!
//! At any time at least one copy is valid. A copy is first written with a checksum of zeros, and gets the right one after the rest is
//! there. Only when that is on the disk is the other copy touched.

use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use sd_basic::id128::sd_id128_from_string;
use sd_basic::random_util::crypto_random_bytes;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error};
use serde_json::Value;

use super::metadata::Metadata;
use crate::lock::Lock;
use sd_crypt::device::{Device, read_exact_at, write_all_at};
use sd_crypt::hash::Hash;

const MAGIC: [&[u8; 6]; 2] = [b"LUKS\xba\xbe", b"SKUL\xba\xbe"];
const BINARY: usize = 4096;
/// Everything behind this is zero.
const BINARY_USED: usize = 512;
const CHECKSUM: std::ops::Range<usize> = 448..512;

/// Where the second copy can be, which is also the size of one: table 1
pub const HEADER_SIZES: [u64; 9] = [
    0x4000, 0x8000, 0x1_0000, 0x2_0000, 0x4_0000, 0x8_0000, 0x10_0000, 0x20_0000, 0x40_0000,
];

const LABEL_MAX: usize = 47;

/// A header as it is on the disk, or as it would be written.
#[derive(Clone, Debug)]
pub struct Header {
    /// Of one copy, with the binary part
    pub size: u64,
    /// Counts the changes.
    pub sequence: u64,
    pub label: String,
    pub subsystem: String,
    pub uuid: String,
    checksum: String,
    salts: [[u8; 64]; 2],
    pub metadata: Metadata,
}

/// One copy that was read, and what it says about itself
struct Copy {
    size: u64,
    sequence: u64,
    label: String,
    subsystem: String,
    uuid: String,
    checksum: String,
    salt: [u8; 64],
    metadata: Metadata,
}

fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(std::array::from_fn(|i| b[at + i]))
}

/// A string with a NUL and nothing behind it.
fn text(b: &[u8]) -> Option<String> {
    let end = b.iter().position(|b| *b == 0)?;
    str::from_utf8(&b[..end]).ok().map(str::to_owned)
}

/// Of a whole copy, whose own checksum counts as zeros.
fn checksum(hash: Hash, copy: &[u8]) -> [u8; 64] {
    let digest = hash.digest(&[&copy[..CHECKSUM.start], &[0; 64], &copy[CHECKSUM.end..]]);
    let mut out = [0; 64];
    let n = digest.len().min(64);
    out[..n].copy_from_slice(&digest[..n]);
    out
}

/// What is not valid is no header, which is all that anybody has to know. The log has the reason.
fn parse(b: &[u8], which: usize, offset: u64) -> Option<Copy> {
    let bad = |what: &str| {
        log_debug!("The LUKS2 header at {offset} is not valid: {what}.");
        None
    };
    if b[..6] != MAGIC[which][..] {
        return None;
    }
    if u16::from_be_bytes([b[6], b[7]]) != 2 {
        return bad("it has another version");
    }
    let size = be64(b, 8);
    if size != b.len() as u64 || !HEADER_SIZES.contains(&size) {
        return bad("it has another size");
    }
    if be64(b, 256) != offset {
        return bad("it belongs somewhere else");
    }
    let algorithm = text(&b[72..104])?;
    let Some(hash) = Hash::from_name(&algorithm) else {
        return bad("the algorithm of the checksum is not known");
    };
    if checksum(hash, b)[..] != b[CHECKSUM] {
        return bad("the checksum is wrong");
    }
    let (Some(label), Some(uuid), Some(subsystem)) =
        (text(&b[24..72]), text(&b[168..208]), text(&b[208..256]))
    else {
        return bad("a string is not valid");
    };
    let area = &b[BINARY..];
    let Some(end) = area.iter().position(|b| *b == 0) else {
        return bad("the JSON does not end");
    };
    let json = match serde_json::from_slice::<Value>(&area[..end]) {
        Ok(json) => json,
        Err(e) => return bad(&format!("it is no JSON: {e}")),
    };
    let metadata = Metadata::new(json, size).ok()?;
    Some(Copy {
        size,
        sequence: be64(b, 16),
        label,
        subsystem,
        uuid,
        checksum: algorithm,
        salt: std::array::from_fn(|i| b[104 + i]),
        metadata,
    })
}

/// Reads the copy at an offset. An error is one of the device: a copy that is not valid is `Ok(None)`.
fn read_copy(device: &Device, which: usize, offset: u64) -> Result<Option<Copy>> {
    let fd = device.open(OFlag::O_RDONLY)?;
    let mut head = [0; BINARY_USED];
    match read_exact_at(fd.as_fd(), &mut head, offset) {
        Ok(()) => {}
        // Too short for a header
        Err(Errno::EIO) => return Ok(None),
        Err(e) => return Err(e),
    }
    let size = be64(&head, 8);
    if head[..6] != MAGIC[which][..] || !HEADER_SIZES.contains(&size) {
        return Ok(None);
    }
    let mut copy = vec![0; size as usize];
    match read_exact_at(fd.as_fd(), &mut copy, offset) {
        Ok(()) => Ok(parse(&copy, which, offset)),
        Err(Errno::EIO) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether something else has been written over the first copy, which is then no damage to be repaired. Nobody who makes one of these
/// leaves the magic of LUKS where it was.
fn has_foreign_signature(device: &Device) -> bool {
    let mut b = vec![0; 128 * 1024];
    let size = device.size().unwrap_or(0).min(b.len() as u64) as usize;
    if device.read_at(&mut b[..size], 0).is_err() {
        return true;
    }
    let at = |offset: usize, magic: &[u8]| b[offset..].starts_with(magic);
    // LUKS1
    (at(0, MAGIC[0]) && at(6, &[0, 1]))
        || at(510, &[0x55, 0xaa])
        || at(512, b"EFI PART")
        || at(4096, b"EFI PART")
        || at(0, b"XFSB")
        || at(0, b"hsqs")
        || at(0, b"integrt\0")
        || at(0, b"verity\0\0")
        || at(1080, &[0x53, 0xef])
        || at(1024, &[0xe2, 0xe1, 0xf5, 0xe0])
        || at(4086, b"SWAPSPACE2")
        || at(4086, b"SWAP-SPACE")
        || at(32769, b"CD001")
        || at(65600, b"_BHRfS_M")
        || (0..4).any(|i| at(512 * i, b"LABELONE"))
        || at(3, b"-FVE-FS-")
}

/// Which copies have to be written anew from the other one
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Repair {
    First,
    Second,
}

/// Decides which copy counts. `None` if there is no header.
fn choose(first: Option<Copy>, second: Option<Copy>) -> Option<(Header, Option<Repair>)> {
    let (newer, other, repair) = match (first, second) {
        (None, None) => return None,
        (Some(a), None) => (a, None, Some(Repair::Second)),
        (None, Some(b)) => (b, None, Some(Repair::First)),
        (Some(a), Some(b)) if a.size != b.size => {
            log_debug!("The copies of the LUKS2 header do not have the same size.");
            return None;
        }
        (Some(a), Some(b)) => match a.sequence.cmp(&b.sequence) {
            std::cmp::Ordering::Equal => (a, Some(b.salt), None),
            std::cmp::Ordering::Greater => (a, None, Some(Repair::Second)),
            std::cmp::Ordering::Less => (b, None, Some(Repair::First)),
        },
    };
    let salts = match (repair, other) {
        (None, Some(second)) => [newer.salt, second],
        (Some(Repair::First), _) => [[0; 64], newer.salt],
        _ => [newer.salt, [0; 64]],
    };
    let header = Header {
        size: newer.size,
        sequence: newer.sequence,
        label: newer.label,
        subsystem: newer.subsystem,
        uuid: newer.uuid,
        checksum: newer.checksum,
        salts,
        metadata: newer.metadata,
    };
    Some((header, repair))
}

fn read_copies(device: &Device) -> Result<Option<(Header, Option<Repair>)>> {
    let first = read_copy(device, 0, 0)?;
    let second = match &first {
        Some(first) => read_copy(device, 1, first.size)?,
        None => {
            let mut found = None;
            for offset in HEADER_SIZES {
                found = read_copy(device, 1, offset)?;
                if found.is_some() {
                    break;
                }
            }
            found
        }
    };
    if first.is_none() && second.is_some() && has_foreign_signature(device) {
        log_error!("Device contains ambiguous signatures, cannot auto-recover LUKS2.");
        log_error!("Please run \"cryptsetup repair\" for recovery.");
        return Ok(None);
    }
    Ok(choose(first, second))
}

impl Header {
    /// Reads the header, and repairs a damaged copy if the other one is all right, as libcryptsetup does. `EINVAL` if there is none.
    pub fn read(device: &Device, locking: bool) -> Result<Self> {
        let lock = locking.then(|| Lock::read(device)).transpose()?;
        let found = read_copies(device)?;
        drop(lock);
        match found {
            None => {
                log_debug!("There is no LUKS2 header on {}.", device.path());
                Err(Errno::EINVAL)
            }
            Some((header, None)) => Ok(header),
            Some((header, Some(_))) => Ok(Self::recover(device, locking).unwrap_or(header)),
        }
    }

    /// Everything is read again, since somebody else may have done it before we have the lock.
    fn recover(device: &Device, locking: bool) -> Result<Self> {
        let _lock = locking.then(|| Lock::write(device)).transpose()?;
        let (mut header, repair) = read_copies(device)?.ok_or(Errno::EINVAL)?;
        let which = match repair {
            None => return Ok(header),
            Some(Repair::First) => 0,
            Some(Repair::Second) => 1,
        };
        log_debug!(
            "Repairing copy {which} of the LUKS2 header on {}.",
            device.path()
        );
        crypto_random_bytes(&mut header.salts[which])?;
        header.write_copy(device, which).map_err(|e| {
            log_debug_errno!(e, "Failed to repair the LUKS2 header, using the good copy")
        })?;
        Ok(header)
    }

    /// A new one, which is not on the disk yet.
    pub fn new(
        size: u64,
        uuid: &str,
        label: &str,
        subsystem: &str,
        metadata: Metadata,
    ) -> Result<Self> {
        if label.len() > LABEL_MAX || subsystem.len() > LABEL_MAX {
            log_error!("Label is too long.");
            return Err(Errno::EINVAL);
        }
        if sd_id128_from_string(uuid).is_err() || uuid.len() >= 40 {
            log_error!("Wrong LUKS UUID format provided.");
            return Err(Errno::EINVAL);
        }
        let mut salts = [[0; 64]; 2];
        for s in &mut salts {
            crypto_random_bytes(s)?;
        }
        Ok(Self {
            size,
            sequence: 1,
            label: label.to_owned(),
            subsystem: subsystem.to_owned(),
            uuid: uuid.to_owned(),
            checksum: "sha256".to_owned(),
            salts,
            metadata,
        })
    }

    /// One copy, `ENOSPC` if the metadata do not fit.
    fn bytes(&self, which: usize) -> Result<Vec<u8>> {
        let mut b = vec![0; self.size as usize];
        let mut put = |at: usize, data: &[u8]| b[at..at + data.len()].copy_from_slice(data);
        put(0, MAGIC[which]);
        put(6, &2u16.to_be_bytes());
        put(8, &self.size.to_be_bytes());
        put(16, &self.sequence.to_be_bytes());
        put(24, self.label.as_bytes());
        put(72, self.checksum.as_bytes());
        put(104, &self.salts[which]);
        put(168, self.uuid.as_bytes());
        put(208, self.subsystem.as_bytes());
        put(256, &(which as u64 * self.size).to_be_bytes());

        let json = self.metadata.text();
        let area = &mut b[BINARY..];
        // The NUL at the end belongs to it.
        if json.len() >= area.len() {
            log_debug!("The LUKS2 metadata do not fit into {} bytes.", area.len());
            return Err(Errno::ENOSPC);
        }
        area[..json.len()].copy_from_slice(json.as_bytes());
        let hash = Hash::from_name(&self.checksum).ok_or(Errno::EINVAL)?;
        let sum = checksum(hash, &b);
        b[CHECKSUM].copy_from_slice(&sum);
        Ok(b)
    }

    fn write_copy(&self, device: &Device, which: usize) -> Result {
        let copy = self.bytes(which)?;
        // What cannot be read again must not be written.
        let offset = which as u64 * self.size;
        if parse(&copy, which, offset).is_none() {
            return Err(Errno::EINVAL);
        }
        let mut unfinished = copy[..BINARY].to_vec();
        unfinished[CHECKSUM].fill(0);
        let fd = device.open(OFlag::O_RDWR)?;
        write_all_at(fd.as_fd(), &unfinished, offset)?;
        write_all_at(fd.as_fd(), &copy[BINARY..], offset + BINARY as u64)?;
        nix::unistd::fsync(&fd)?;
        write_all_at(fd.as_fd(), &copy[..BINARY], offset)?;
        nix::unistd::fsync(&fd)
    }

    /// Writes both copies, one after the other. The caller has the lock.
    pub fn write(&mut self, device: &Device) -> Result {
        // Neither is touched if one of them cannot be made.
        let mut next = self.clone();
        next.sequence = self.sequence.checked_add(1).ok_or(Errno::EOVERFLOW)?;
        next.bytes(0)?;
        next.bytes(1)?;
        for which in [0, 1] {
            next.write_copy(device, which).map_err(|e| {
                log_debug_errno!(
                    e,
                    "Failed to write the LUKS2 header at {}",
                    which as u64 * self.size
                )
            })?;
        }
        *self = next;
        Ok(())
    }

    /// Writes both copies to another device than the one they are from. The caller has the lock.
    pub fn write_as_it_is(&self, device: &Device) -> Result {
        self.write_copy(device, 0)?;
        self.write_copy(device, 1)
    }

    /// Whether the header on the disk is still the one that this has come from. The caller has the lock.
    pub fn is_current(&self, device: &Device) -> Result {
        let found = read_copies(device)?;
        if found.is_some_and(|(h, _)| {
            h.sequence == self.sequence && h.uuid == self.uuid && h.metadata == self.metadata
        }) {
            return Ok(());
        }
        log_error!(
            "Somebody else has written the header of {} in the meantime.",
            device.path()
        );
        Err(Errno::EINVAL)
    }
}

#[cfg(test)]
#[path = "../tests/luks2_header.rs"]
mod tests;
