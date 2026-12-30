//! The two copies of a LUKS2 header on a device: a binary part with the JSON behind it. From `lib/luks2/luks2_disk_metadata.c`.
//!
//! At any time at least one copy is valid. A copy is first written with a checksum of zeros, and gets the right one after the rest is
//! there. Only when that is on the disk is the other copy touched.

use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use sd_basic::random_util::crypto_random_bytes;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error};
use sd_blkid::{Filter, PartitionFlags, Probe, SuperblockFlags};
use sd_crypt::device::{Device, read_exact_at};
use sd_crypt::hash::Hash;

use super::metadata::{BINARY, HEADER_SIZE_MAX, HEADER_SIZES, Metadata};
use crate::device;
use crate::lock::Lock;

const MAGIC: [&[u8; 6]; 2] = [b"LUKS\xba\xbe", b"SKUL\xba\xbe"];
const CHECKSUM: std::ops::Range<usize> = 448..512;

const LABEL: usize = 48;
const UUID: usize = 40;
const SALT: usize = 64;

/// A header as it is on the disk, or as it would be written.
#[derive(Clone, Debug, PartialEq)]
pub struct Header {
    /// Of one copy, with the binary part
    pub size: u64,
    /// Counts the changes.
    pub sequence: u64,
    // These are bytes, since nobody checks them and they have to stay what they are.
    label: Vec<u8>,
    subsystem: Vec<u8>,
    uuid: Vec<u8>,
    checksum: Vec<u8>,
    salts: [[u8; SALT]; 2],
    pub metadata: Metadata,
    /// How long the JSON on the device is, so that no more has to be written. 0 if it is not known.
    json_end: u64,
}

/// One copy that was read
struct Copy {
    binary: Box<[u8; BINARY]>,
    json: Vec<u8>,
}

/// Why there is no copy
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Broken {
    /// The checksum is right, but the metadata are not valid.
    Obsolete,
    /// As above, but libcryptsetup might think otherwise.
    Unsupported,
    Bad,
    Io,
}

fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(std::array::from_fn(|i| b[at + i]))
}

/// A string in a field, which always has room for a NUL.
fn text(field: &[u8]) -> Vec<u8> {
    let field = &field[..field.len() - 1];
    field.iter().take_while(|b| **b != 0).copied().collect()
}

/// Of a whole copy, whose own checksum counts as zeros
fn checksum(algorithm: &[u8], binary: &[u8; BINARY], json: &[u8]) -> Option<Vec<u8>> {
    let hash = Hash::from_name(str::from_utf8(algorithm).ok()?)?;
    Some(hash.digest(&[
        &binary[..CHECKSUM.start],
        &[0; 64],
        &binary[CHECKSUM.end..],
        json,
    ]))
}

/// `hdr_read_disk()`
fn read_copy(device: &Device, which: usize, offset: u64) -> std::result::Result<Copy, Broken> {
    let bad = |what: &str| {
        log_debug!("The LUKS2 header at {offset} is not valid: {what}.");
        Broken::Bad
    };
    let fd = device.open(OFlag::O_RDONLY).map_err(|_e| Broken::Io)?;
    let mut binary = Box::new([0; BINARY]);
    read_exact_at(fd.as_fd(), &mut binary[..], offset).map_err(|_e| Broken::Io)?;
    if binary[..6] != MAGIC[which][..] {
        return Err(Broken::Bad);
    }
    if u16::from_be_bytes([binary[6], binary[7]]) != 2 {
        return Err(bad("it has another version"));
    }
    if be64(&binary[..], 256) != offset {
        return Err(bad("it belongs somewhere else"));
    }
    let size = be64(&binary[..], 8);
    if !(HEADER_SIZES[0]..=HEADER_SIZE_MAX).contains(&size) || which == 1 && size != offset {
        return Err(bad("it has a size that does not exist"));
    }
    let mut json = vec![0; size as usize - BINARY];
    read_exact_at(fd.as_fd(), &mut json, offset + BINARY as u64).map_err(|_e| Broken::Io)?;
    let algorithm = text(&binary[72..104]);
    match checksum(&algorithm, &binary, &json) {
        None => Err(bad("the algorithm of the checksum is not known")),
        Some(c) if !binary[CHECKSUM].starts_with(&c) => Err(bad("the checksum is wrong")),
        Some(_) => Ok(Copy { binary, json }),
    }
}

impl Copy {
    fn sequence(&self) -> u64 {
        be64(&self.binary[..], 16)
    }

    fn size(&self) -> u64 {
        be64(&self.binary[..], 8)
    }

    fn metadata(&self) -> std::result::Result<(Metadata, u64), Broken> {
        Metadata::parse(&self.json, self.size()).map_err(|e| {
            log_debug!("LUKS2 metadata are not valid: {e}.");
            if e.unsupported {
                Broken::Unsupported
            } else {
                Broken::Obsolete
            }
        })
    }

    fn salt(&self) -> [u8; SALT] {
        std::array::from_fn(|i| self.binary[104 + i])
    }
}

/// `detect_device_signatures()`: whether something else has been written over a copy, which is then no damage to be repaired.
fn has_foreign_signature(device: &Device) -> bool {
    let Ok(mut probe) = Probe::from_path(device.path()) else {
        return true;
    };
    probe.enable_partitions(true);
    probe.set_partition_flags(PartitionFlags::empty());
    probe.enable_superblocks(true);
    probe.set_superblock_flags(SuperblockFlags::TYPE);
    probe.filter_superblocks_type(Filter::NotIn, &["crypto_LUKS"]);
    match probe.do_safeprobe() {
        Ok(found) => found,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to look for other signatures on {}",
                device.path()
            );
            true
        }
    }
}

/// Whether what is found may be changed
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repair {
    /// A damaged copy is written again from the other one, unless there are signs that this is no damage.
    Safe,
    /// It is written again in any case, `crypt_repair()`.
    Forced,
}

impl Header {
    fn from_copies(good: &Copy, metadata: Metadata, salts: [[u8; SALT]; 2], json_end: u64) -> Self {
        let b = &good.binary;
        Self {
            size: good.size(),
            sequence: good.sequence(),
            label: text(&b[24..24 + LABEL]),
            checksum: text(&b[72..104]),
            uuid: text(&b[168..168 + UUID]),
            subsystem: text(&b[208..208 + LABEL]),
            salts,
            metadata,
            json_end,
        }
    }

    /// `LUKS2_hdr_read()`. `EINVAL` if there is no valid header, `EIO` if there cannot be one.
    pub fn read(device: &Device, locking: bool, repair: Repair) -> Result<Self> {
        let lock = locking.then(|| Lock::read(device)).transpose()?;
        let found = Self::read_locked(device, Some((repair, false)), locking);
        drop(lock);
        if found != Err(Errno::EAGAIN) {
            return found;
        }
        // Everything is read again, since somebody else may have repaired it before we have the lock.
        let _lock = locking.then(|| Lock::write(device)).transpose()?;
        Self::read_locked(device, Some((repair, true)), locking)
    }

    /// Without a change to the device, for the file of a backup
    pub fn read_only(device: &Device, locking: bool) -> Result<Self> {
        let _lock = locking.then(|| Lock::read(device)).transpose()?;
        Self::read_locked(device, None, locking)
    }

    /// `LUKS2_disk_hdr_read()`. `EAGAIN` if something has to be repaired, for which the lock has to be another one than that for reading.
    fn read_locked(device: &Device, repair: Option<(Repair, bool)>, locking: bool) -> Result<Self> {
        let first = read_copy(device, 0, 0);
        // Without the first one its size is not known.
        let one = first.as_ref().ok().map(|c| [c.size()]);
        let mut second = Err(Broken::Bad);
        for offset in one.as_ref().map_or(&HEADER_SIZES[..], |s| &s[..]) {
            second = read_copy(device, 1, *offset);
            if second.is_ok() {
                break;
            }
        }
        let both_unreadable = matches!((&first, &second), (Err(Broken::Io), Err(Broken::Io)));

        let mut metadata = [&first, &second].map(|c| match c {
            Ok(c) => c.metadata(),
            Err(e) => Err(*e),
        });
        // It may well be what the owner wants to have, and not the other copy, which would take its place.
        let newest = |which: usize, other: usize| {
            let sequence =
                |c: &std::result::Result<Copy, Broken>| c.as_ref().map_or(0, Copy::sequence);
            let copies = [&first, &second];
            matches!(metadata[which], Err(Broken::Unsupported))
                && (metadata[other].is_err() || sequence(copies[which]) >= sequence(copies[other]))
        };
        if newest(0, 1) || newest(1, 0) {
            log_error!(
                "The LUKS2 header on {} has something in it that is not supported here.",
                device.path()
            );
            return Err(Errno::EINVAL);
        }
        // Only the newer one counts.
        if let ([Ok(_), Ok(_)], Ok(a), Ok(b)) = (&metadata, &first, &second)
            && a.sequence() != b.sequence()
        {
            metadata[usize::from(a.sequence() > b.sequence())] = Err(Broken::Obsolete);
        }
        let json_end = metadata.iter().flatten().map(|(_, end)| *end).max();
        let json_end = json_end.unwrap_or_default();
        let [a, b] = metadata;
        let (good, metadata, broken) = match (a, b, &first, &second) {
            (Ok((m, _)), b, Ok(c), _) => (c, m, b.is_err().then_some(1)),
            (Err(_), Ok((m, _)), _, Ok(c)) => (c, m, Some(0)),
            _ if both_unreadable => return Err(Errno::EIO),
            _ => return Err(Errno::EINVAL),
        };
        device::check_size(device, metadata.size(), false)?;

        let salt = |c: &std::result::Result<Copy, Broken>| c.as_ref().map_or([0; SALT], Copy::salt);
        let mut header = Self::from_copies(good, metadata, [salt(&first), salt(&second)], json_end);
        let (Some(which), Some((repair, writable))) = (broken, repair) else {
            return Ok(header);
        };
        log_debug!(
            "Copy {which} of the LUKS2 header on {} requires recovery.",
            device.path()
        );
        if repair == Repair::Safe && has_foreign_signature(device) {
            log_error!(
                "Device contains ambiguous signatures, cannot auto-recover LUKS2.\n\
                 Please run \"cryptsetup repair\" for recovery."
            );
            return Err(Errno::EINVAL);
        }
        // Without a lock nobody can tell a copy that is broken from one that is just being written.
        if repair == Repair::Safe && !locking {
            return Ok(header);
        }
        if locking && !writable {
            return Err(Errno::EAGAIN);
        }
        crypto_random_bytes(&mut header.salts[which])?;
        if let Err(e) = header.write_copy(device, which, true) {
            log_debug_errno!(e, "Failed to repair the LUKS2 header, using the good copy");
        }
        Ok(header)
    }

    /// A new one, which is not on the disk yet.
    pub fn new(uuid: &str, metadata: Metadata) -> Result<Self> {
        let mut salts = [[0; SALT]; 2];
        for s in &mut salts {
            crypto_random_bytes(s)?;
        }
        Ok(Self {
            size: metadata.metadata_size(),
            sequence: 1,
            label: Vec::new(),
            subsystem: Vec::new(),
            uuid: uuid.as_bytes().to_vec(),
            checksum: b"sha256".to_vec(),
            salts,
            metadata,
            json_end: 0,
        })
    }

    pub fn uuid(&self) -> String {
        String::from_utf8_lossy(&self.uuid).into_owned()
    }

    pub fn label(&self) -> String {
        String::from_utf8_lossy(&self.label).into_owned()
    }

    pub fn subsystem(&self) -> String {
        String::from_utf8_lossy(&self.subsystem).into_owned()
    }

    pub fn set_uuid(&mut self, uuid: &str) {
        self.uuid = uuid.as_bytes().to_vec();
    }

    /// `LUKS2_hdr_labels()`
    pub fn set_labels(&mut self, label: &str, subsystem: &str) -> Result {
        if label.len() >= LABEL || subsystem.len() >= LABEL {
            log_error!("Label is too long.");
            return Err(Errno::EINVAL);
        }
        self.label = label.as_bytes().to_vec();
        self.subsystem = subsystem.as_bytes().to_vec();
        Ok(())
    }

    /// The binary part of a copy, `hdr_to_disk()`, still without its checksum
    fn binary(&self, which: usize) -> Box<[u8; BINARY]> {
        let mut b = Box::new([0; BINARY]);
        let mut put = |at: usize, data: &[u8]| b[at..at + data.len()].copy_from_slice(data);
        put(0, MAGIC[which]);
        put(6, &2u16.to_be_bytes());
        put(8, &self.size.to_be_bytes());
        put(16, &self.sequence.to_be_bytes());
        put(24, &self.label);
        put(72, &self.checksum);
        put(104, &self.salts[which]);
        put(168, &self.uuid);
        put(208, &self.subsystem);
        put(256, &(which as u64 * self.size).to_be_bytes());
        b
    }

    /// `hdr_write_disk()`. The JSON is only written as far as there was some before, unless all of the area is wanted.
    fn write_copy(&self, device: &Device, which: usize, whole: bool) -> Result {
        let offset = which as u64 * self.size;
        let text = self.metadata.text();
        let mut json = vec![0; self.size as usize - BINARY];
        json[..text.len()].copy_from_slice(text.as_bytes());
        let end = if whole || self.json_end == 0 {
            json.len()
        } else {
            text.len().max(self.json_end as usize).min(json.len())
        };
        let mut binary = self.binary(which);
        let fd = device.open(OFlag::O_RDWR)?;
        device::write_at(fd.as_fd(), &binary[..], offset)?;
        device::write_at(fd.as_fd(), &json[..end], offset + BINARY as u64)?;
        let sum = checksum(&self.checksum, &binary, &json).ok_or(Errno::EINVAL)?;
        binary[CHECKSUM][..sum.len()].copy_from_slice(&sum);
        device::write_at(fd.as_fd(), &binary[..], offset)?;
        nix::unistd::fsync(&fd)
    }

    /// Whether it can be written. For whoever has to change something else on the device before that.
    pub fn check(&mut self, device: &Device) -> Result<String> {
        self.metadata.erase_unused_digests();
        super::validate::validate(&self.metadata, self.size).map_err(|e| {
            log_debug!("The LUKS2 metadata would not be valid: {e}.");
            Errno::EINVAL
        })?;
        device::check_size(device, self.metadata.size(), true)?;
        let text = self.metadata.text();
        // The NUL at the end belongs to it.
        if text.len() >= self.size as usize - BINARY {
            log_debug!("JSON is too large ({} bytes).", text.len());
            return Err(Errno::EINVAL);
        }
        Ok(text)
    }

    /// `LUKS2_hdr_write()`: both copies, one after the other. The caller has the lock. Nothing is written that could not be read again. With
    /// `whole` nothing of a header that was there before is left.
    pub fn write(&mut self, device: &Device, whole: bool) -> Result {
        let text = self.check(device)?;
        self.sequence = self.sequence.checked_add(1).ok_or(Errno::EOVERFLOW)?;
        for which in [0, 1] {
            self.write_copy(device, which, whole).map_err(|e| {
                // What is there now is not known.
                self.json_end = 0;
                log_debug_errno!(e, "Failed to write copy {which} of the LUKS2 header")
            })?;
        }
        self.json_end = text.len() as u64;
        Ok(())
    }

    /// After an error nobody knows what is on the device.
    pub fn forget_disk(&mut self) {
        self.json_end = 0;
    }

    /// `LUKS2_check_sequence_id()`: whether nobody else has changed the header since we have read it. The caller has the lock.
    pub fn check_sequence(&self, device: &Device) -> Result {
        let mut b = [0; 512];
        read_exact_at(device.open(OFlag::O_RDONLY)?.as_fd(), &mut b, 0)?;
        // Without a header of this volume there is nothing that somebody could have changed.
        let ours = b[..6] == MAGIC[0][..]
            && u16::from_be_bytes([b[6], b[7]]) == 2
            && text(&b[168..168 + UUID]) == self.uuid;
        if !ours || be64(&b, 16) == self.sequence {
            return Ok(());
        }
        log_error!("Detected attempt for concurrent LUKS2 metadata update. Aborting operation.");
        Err(Errno::EINVAL)
    }
}

/// `LUKS2_hdr_version_unlocked()`: 0 if the first copy does not say.
pub fn version(device: &Device) -> u16 {
    let mut b = [0; 8];
    match device.read_at(&mut b, 0) {
        Ok(()) if b[..6] == MAGIC[0][..] => u16::from_be_bytes([b[6], b[7]]),
        _ => 0,
    }
}

#[cfg(test)]
#[path = "../tests/luks2_header.rs"]
mod tests;
