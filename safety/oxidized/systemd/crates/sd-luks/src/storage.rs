//! Encrypted areas of a device that are read and written from here, for key slots and offline encryption.
//!
//! [`SectorCipher`] has AES-XTS for everybody, and for root what the kernel offers to user space. The other ciphers go through a dm-crypt
//! device that exists only for this moment, which takes root as well. libcryptsetup does the same, see its `lib/utils_storage_wrappers.c`.

use std::os::fd::AsFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

use nix::fcntl::OFlag;
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};

use sd_crypt::cipher::{CipherSpec, Direction};
use sd_crypt::device::{Device, SECTOR_SIZE, read_exact_at};
use sd_crypt::dm::{Dm, Remove, TableFlags, node};
use sd_crypt::table::{CryptKey, CryptTable};

use crate::device::write_at;
use crate::sectors::SectorCipher;

/// A device that goes away when this does.
struct TemporaryDevice {
    dm: Dm,
    name: String,
}

impl Drop for TemporaryDevice {
    fn drop(&mut self) {
        let how = Remove {
            force: true,
            deferred: false,
        };
        if let Err(e) = self.dm.remove(&self.name, how) {
            log_debug_errno!(
                e,
                "Failed to remove the temporary device {}, ignoring",
                self.name
            );
        }
    }
}

enum Access {
    UserSpace(SectorCipher),
    DeviceMapper(TemporaryDevice),
}

/// A part of a device that is encrypted in a way of its own.
pub struct Storage {
    device: Rc<Device>,
    /// In bytes, and so is the size
    offset: u64,
    size: u64,
    access: Access,
}

/// What an area is encrypted with. Its first sector has the number 0 for the initialization vectors.
#[derive(Clone, Copy)]
pub struct Encryption<'a> {
    pub cipher: &'a CipherSpec,
    pub key: &'a [u8],
    pub sector_size: u32,
}

impl Storage {
    /// The area of a key slot. `ENOTSUP`, `ENOENT` or `EIO` if there is no way to do it.
    pub fn open(
        device: &Rc<Device>,
        offset: u64,
        size: u64,
        encryption: Encryption<'_>,
    ) -> Result<Self> {
        Self::open_with(device, offset, size, encryption, SectorCipher::new)
    }

    /// The data of a volume, which only the kernel encrypts: `xts-mode` is for key slots, see lib.rs.
    pub fn open_for_data(
        device: &Rc<Device>,
        offset: u64,
        size: u64,
        encryption: Encryption<'_>,
    ) -> Result<Self> {
        Self::open_with(device, offset, size, encryption, SectorCipher::with_kernel)
    }

    fn open_with(
        device: &Rc<Device>,
        offset: u64,
        size: u64,
        encryption: Encryption<'_>,
        new: fn(&CipherSpec, &[u8], u32, bool) -> Result<SectorCipher>,
    ) -> Result<Self> {
        let sector = u64::from(encryption.sector_size);
        if size == 0 || !size.is_multiple_of(sector) || !offset.is_multiple_of(SECTOR_SIZE) {
            return Err(Errno::EINVAL);
        }
        let Encryption {
            cipher,
            key,
            sector_size,
        } = encryption;
        let access = match new(cipher, key, sector_size, false) {
            Ok(c) => Access::UserSpace(c),
            // Whether a key of another size is right is up to the kernel as well.
            Err(Errno::ENOTSUP | Errno::ENOENT | Errno::EINVAL) => {
                log_debug!("Using a temporary dm-crypt device for {cipher}.");
                Access::DeviceMapper(Self::map(device, offset, size, encryption)?)
            }
            Err(e) => return Err(e),
        };
        Ok(Self {
            device: Rc::clone(device),
            offset,
            size,
            access,
        })
    }

    fn map(
        device: &Rc<Device>,
        offset: u64,
        size: u64,
        encryption: Encryption<'_>,
    ) -> Result<TemporaryDevice> {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dm = Dm::open().map_err(|e| {
            log_debug_errno!(e, "Cannot use the device mapper");
            Errno::ENOTSUP
        })?;
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("temporary-cryptsetup-{}-{n}", std::process::id());
        device.make_block()?;
        let usable = device.usable(false, offset / SECTOR_SIZE, Some(size / SECTOR_SIZE))?;
        let table = CryptTable {
            cipher: encryption.cipher.to_string(),
            key: CryptKey::Inline(Erased::from(encryption.key.to_vec())),
            iv_offset: 0,
            device: device.number()?,
            offset: offset / SECTOR_SIZE,
            flags: 0,
            sector_size: encryption.sector_size,
            large_iv: false,
            integrity: None,
        };
        let flags = TableFlags {
            readonly: usable.readonly,
            private: true,
        };
        dm.create(
            &name,
            &format!("CRYPT-TEMP-{name}"),
            &[table.target(0, usable.size)],
            flags,
        )
        .map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to set up a temporary device for {}",
                encryption.cipher
            );
            Errno::EIO
        })?;
        Ok(TemporaryDevice { dm, name })
    }

    fn check(&self, offset: u64, size: usize) -> Result {
        let end = offset.checked_add(size as u64);
        if end.is_some_and(|end| end <= self.size) {
            Ok(())
        } else {
            Err(Errno::EINVAL)
        }
    }

    /// Reads whole sectors. The offset counts from the beginning of the area.
    pub fn read(&self, buffer: &mut [u8], offset: u64) -> Result {
        self.check(offset, buffer.len())?;
        match &self.access {
            Access::UserSpace(cipher) => {
                self.device.read_at(buffer, self.offset + offset)?;
                cipher.crypt(Direction::Decrypt, offset / SECTOR_SIZE, buffer)
            }
            Access::DeviceMapper(t) => {
                let device = Device::new(&node(&t.name))?;
                read_exact_at(device.open(OFlag::O_RDONLY)?.as_fd(), buffer, offset)
            }
        }
    }

    /// Writes whole sectors, and returns when they are on the disk. The buffer is encrypted in place.
    pub fn write(&self, buffer: &mut [u8], offset: u64) -> Result {
        self.check(offset, buffer.len())?;
        match &self.access {
            Access::UserSpace(cipher) => {
                cipher.crypt(Direction::Encrypt, offset / SECTOR_SIZE, buffer)?;
                let fd = self.device.open(OFlag::O_RDWR)?;
                write_at(fd.as_fd(), buffer, self.offset + offset)?;
                nix::unistd::fsync(&fd)
            }
            Access::DeviceMapper(t) => {
                let device = Device::new(&node(&t.name))?;
                let fd = device.open(OFlag::O_RDWR)?;
                write_at(fd.as_fd(), buffer, offset)?;
                nix::unistd::fsync(&fd)
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/storage.rs"]
mod tests;
