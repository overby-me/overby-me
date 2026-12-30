//! What formatting needs to know about a device, and overwriting it, from `lib/utils_device.c` and `lib/utils_wipe.c`.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

use nix::fcntl::OFlag;
use nix::sys::stat::{major, minor};
use sd_basic::random_util::crypto_random_bytes;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error};
use sd_crypt::device::{Device, write_all_at};
#[cfg(test)]
use tests::record;

/// What data are aligned to if the device wants nothing else
const DEFAULT_ALIGNMENT: u64 = 1 << 20;
const SECTOR_MAX: u32 = 4096;
const WIPE_BLOCK: u64 = 1 << 20;

/// All that this crate writes goes through here, so that tests can see in which order that happens.
pub fn write_at(fd: BorrowedFd<'_>, buffer: &[u8], offset: u64) -> Result {
    #[cfg(test)]
    record(buffer, offset);
    write_all_at(fd, buffer, offset)
}

/// `device_fallocate()`: gives a file this size, `ENOTBLK` if it is none.
fn grow(device: &Device, size: u64) -> Result {
    // Not `device.open()`, it may have a loop device already.
    let path = std::path::Path::new(device.given_path());
    if !path.is_file() {
        return Err(Errno::ENOTBLK);
    }
    let fd = std::fs::File::options().write(true).open(path);
    let fd = fd.map_err(|e| Errno::from_raw(e.raw_os_error().unwrap_or(libc::EIO)))?;
    let size = i64::try_from(size).map_err(|_e| Errno::EFBIG)?;
    // SAFETY: only integers are passed. The function returns the error.
    match unsafe { libc::posix_fallocate(fd.as_raw_fd(), 0, size) } {
        0 => {
            device.refresh_loop_size();
            Ok(())
        }
        e => Err(Errno::from_raw(e)),
    }
}

/// Whether it is a file for which there is so much room.
pub fn can_grow(device: &Device, size: u64) -> bool {
    grow(device, size).is_ok()
}

/// `device_check_size()`: whether so many bytes fit on it. A file grows if it may.
pub fn check_size(device: &Device, needed: u64, may_grow: bool) -> Result {
    let size = device.size().map_err(|e| {
        log_debug_errno!(e, "Failed to get the size of {}", device.path());
        Errno::EIO
    })?;
    if needed <= size {
        return Ok(());
    }
    if may_grow {
        match grow(device, needed) {
            Ok(()) => return Ok(()),
            Err(Errno::ENOTBLK) => {}
            Err(e) => {
                log_error!(
                    "Cannot grow {} to {needed} bytes ({}).",
                    device.path(),
                    e.desc()
                );
                return Err(Errno::EINVAL);
            }
        }
    }
    log_error!(
        "Device {} is too small. Need at least {needed} bytes.",
        device.path()
    );
    Err(Errno::EINVAL)
}

/// `device_check_access()`: whether it can be written, and nobody else uses it.
pub fn check_access(device: &Device) -> Result {
    let path = device.path();
    let exclusive = if device.is_block() {
        OFlag::O_EXCL
    } else {
        OFlag::empty()
    };
    let opened = match device.open(OFlag::O_RDWR | exclusive) {
        Err(Errno::EROFS) => device.open(OFlag::O_RDONLY | exclusive),
        r => r,
    };
    opened.map(drop).map_err(|e| match e {
        Errno::EBUSY => {
            log_error!("Cannot use device {path} which is in use (already mapped or mounted).");
            e
        }
        Errno::EACCES => {
            log_error!("Cannot use device {path}, permission denied.");
            e
        }
        _ => {
            log_error!("Cannot get info about device {path}.");
            Errno::EINVAL
        }
    })
}

/// Zones are written from their beginning on only, which a header is not.
pub fn is_zoned(device: &Device) -> bool {
    let Ok(d) = device.devnum() else {
        return false;
    };
    let attribute = |suffix| {
        let path = format!("/sys/dev/block/{}:{}/{suffix}", major(d), minor(d));
        sd_basic::fileio::read_one_line_file(&path).ok()
    };
    let zoned = attribute("queue/zoned").or_else(|| attribute("../queue/zoned"));
    zoned.is_some_and(|z| z != "none")
}

/// `device_topology_alignment()`: what data on the device should be aligned to, and with which offset, in bytes.
pub fn alignment(device: &Device) -> (u64, u64) {
    let Some(t) = device.topology() else {
        return (DEFAULT_ALIGNMENT, 0);
    };
    let (minimum, optimal) = (u64::from(t.minimum_io), u64::from(t.optimal_io));
    let offset = if t.alignment_offset > i32::MAX as u32 {
        0
    } else {
        t.alignment_offset.into()
    };
    let mut wanted = minimum;
    // Some enclosures for USB report nonsense.
    if minimum != 0
        && optimal > minimum
        && optimal.is_multiple_of(minimum)
        && optimal.is_multiple_of(4096)
    {
        wanted = optimal;
    } else if optimal != 0 && optimal != minimum {
        log_error!("Ignoring bogus optimal-io size for data device ({optimal} bytes).");
    }
    if wanted == 0 || DEFAULT_ALIGNMENT.is_multiple_of(wanted) {
        wanted = DEFAULT_ALIGNMENT;
    }
    (wanted, offset)
}

/// `device_optimal_encryption_sector_size()`
pub fn best_sector_size(device: &Device) -> u32 {
    if !device.is_block() {
        // The size of the blocks of nearly all file systems
        return SECTOR_MAX;
    }
    let (logical, physical) = (device.block_size(), device.physical_block_size());
    if logical >= SECTOR_MAX {
        return if logical.is_multiple_of(SECTOR_MAX) {
            SECTOR_MAX
        } else {
            512
        };
    }
    if logical >= physical
        || !(513..=SECTOR_MAX).contains(&physical)
        || !physical.is_multiple_of(logical)
    {
        return logical;
    }
    physical
}

/// The patterns of Peter Gutmann, for what can be read from an old disk after it was overwritten once
const PATTERNS: [[u8; 3]; 27] = {
    const fn same(b: u8) -> [u8; 3] {
        [b, b, b]
    }
    [
        same(0x55),
        same(0xaa),
        [0x92, 0x49, 0x24],
        [0x49, 0x24, 0x92],
        [0x24, 0x92, 0x49],
        same(0x00),
        same(0x11),
        same(0x22),
        same(0x33),
        same(0x44),
        same(0x55),
        same(0x66),
        same(0x77),
        same(0x88),
        same(0x99),
        same(0xaa),
        same(0xbb),
        same(0xcc),
        same(0xdd),
        same(0xee),
        same(0xff),
        [0x92, 0x49, 0x24],
        [0x49, 0x24, 0x92],
        [0x24, 0x92, 0x49],
        [0x6d, 0xb6, 0xdb],
        [0xb6, 0xdb, 0x6d],
        [0xdb, 0x6d, 0xb6],
    ]
};

/// Overwrites a part with random data.
pub fn wipe_random(device: &Device, offset: u64, length: u64) -> Result {
    let fd = device.open(OFlag::O_RDWR)?;
    let mut noise = vec![0; length.min(WIPE_BLOCK) as usize];
    let mut done = 0;
    while done < length {
        let n = (length - done).min(WIPE_BLOCK) as usize;
        crypto_random_bytes(&mut noise[..n])?;
        write_at(fd.as_fd(), &noise[..n], offset + done)?;
        done += n as u64;
    }
    nix::unistd::fsync(&fd)
}

/// `CRYPT_WIPE_SPECIAL`: overwrites key material. On a rotating disk that takes some time.
pub fn wipe_secret(device: &Device, offset: u64, length: u64) -> Result {
    if device.is_rotational() {
        log_debug!("Wiping {length} bytes of a rotational device several times.");
        let fd = device.open(OFlag::O_RDWR)?;
        let size = usize::try_from(length).map_err(|_e| Errno::EINVAL)?;
        let mut buffer = vec![0u8; size];
        for turn in 0..39 {
            match turn {
                0..5 | 32..38 => crypto_random_bytes(&mut buffer)?,
                5..32 => {
                    let pattern = PATTERNS[turn - 5].iter().cycle();
                    buffer.iter_mut().zip(pattern).for_each(|(b, p)| *b = *p);
                }
                _ => buffer.fill(0xff),
            }
            write_at(fd.as_fd(), &buffer, offset)?;
            // Otherwise only the last turn would reach the disk.
            nix::unistd::fdatasync(&fd)?;
        }
    }
    wipe_random(device, offset, length)
}

#[cfg(test)]
#[path = "tests/device.rs"]
pub mod tests;
