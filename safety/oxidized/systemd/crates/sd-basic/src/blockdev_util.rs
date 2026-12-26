//! Of `src/shared/blockdev-util.c` and `src/shared/btrfs-util.c` only what finds out which block
//! device a file system is on.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fstat, stat};
use nix::unistd::{AccessFlags, access};

use crate::devnum_util::{format_devnum, parse_devnum};
use crate::errno::errno_of;
use crate::fileio::read_one_line_file;
use crate::filesystems::BTRFS_SUPER_MAGIC;
use crate::fs_util::xopenat;
use crate::path_util::path_equal;
use crate::stat_util::{fd_is_fs_type, stat_verify_block};
use crate::{Errno, Result};

#[repr(C)]
struct FsInfoArgs {
    max_id: u64,
    num_devices: u64,
    rest: [u64; 126],
}

#[repr(C)]
struct DevInfoArgs {
    devid: u64,
    rest: [u64; 383],
    path: [u8; 1024],
}

const BTRFS_IOC_FS_INFO: u32 = 0x8400_941f;
const BTRFS_IOC_DEV_INFO: u32 = 0xd000_941e;

/// The device of a file system that has only one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BtrfsBlockDevice {
    /// Its number within the file system.
    pub devid: u64,
    pub path: String,
    pub devnum: libc::dev_t,
}

/// See [`btrfs_get_block_device_at_full`].
pub fn btrfs_get_block_device_at(
    dir_fd: BorrowedFd<'_>,
    path: &str,
) -> Result<Option<libc::dev_t>> {
    Ok(btrfs_get_block_device_at_full(dir_fd, path)?.map(|d| d.devnum))
}

/// `None` if there are several, `ENOTTY` if this is not btrfs.
pub fn btrfs_get_block_device_at_full(
    dir_fd: BorrowedFd<'_>,
    path: &str,
) -> Result<Option<BtrfsBlockDevice>> {
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    let fd = xopenat(dir_fd, path, flags)?;
    if !fd_is_fs_type(fd.as_fd(), BTRFS_SUPER_MAGIC)? {
        return Err(Errno::ENOTTY);
    }
    let mut fsi = FsInfoArgs {
        max_id: 0,
        num_devices: 0,
        rest: [0; 126],
    };
    // SAFETY: the structure has the size that the request encodes.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), BTRFS_IOC_FS_INFO as _, &raw mut fsi) })?;
    if fsi.num_devices != 1 {
        return Ok(None);
    }
    for devid in 1..=fsi.max_id {
        let mut di = DevInfoArgs {
            devid,
            rest: [0; 383],
            path: [0; 1024],
        };
        // SAFETY: the structure has the size that the request encodes.
        match Errno::result(unsafe {
            libc::ioctl(fd.as_raw_fd(), BTRFS_IOC_DEV_INFO as _, &raw mut di)
        }) {
            Err(Errno::ENODEV) => continue,
            r => r?,
        };
        let path = di.path.split(|b| *b == 0).next().unwrap_or_default();
        let path = std::str::from_utf8(path).map_err(|_e| Errno::EILSEQ)?;
        // For a root file system mounted without an initrd the kernel does not tell the actual
        // name, see https://bugzilla.kernel.org/show_bug.cgi?id=89721.
        if path_equal(path, "/dev/root") {
            return Err(Errno::EUCLEAN);
        }
        let st = stat(path)?;
        stat_verify_block(&st)?;
        return if libc::major(st.st_rdev) == 0 {
            Err(Errno::ENODEV)
        } else {
            Ok(Some(BtrfsBlockDevice {
                devid,
                path: path.to_owned(),
                devnum: st.st_rdev,
            }))
        };
    }
    Err(Errno::ENODEV)
}

/// The block device that the file system is on, the outermost one if they are stacked. `None` if
/// it is on none, or on several.
pub fn get_block_device_fd(fd: BorrowedFd<'_>) -> Result<Option<libc::dev_t>> {
    let st = fstat(fd)?;
    if libc::major(st.st_dev) != 0 {
        return Ok(Some(st.st_dev));
    }
    match btrfs_get_block_device_at(fd, "") {
        Err(Errno::ENOTTY) => Ok(None),
        r => r,
    }
}

pub fn get_block_device(path: &str) -> Result<Option<libc::dev_t>> {
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    get_block_device_fd(nix::fcntl::open(path, flags, Mode::empty())?.as_fd())
}

/// Whether the device is a dm-crypt one, or all devices it consists of are.
fn blockdev_is_encrypted(sysfs_path: &str, depth_left: u32) -> Result<bool> {
    if depth_left == 0 {
        return Err(Errno::EINVAL);
    }
    match read_one_line_file(&format!("{sysfs_path}/dm/uuid")) {
        Ok(uuid) if uuid.starts_with("CRYPT-") => return Ok(true),
        Ok(_) | Err(Errno::ENOENT) => {}
        Err(e) => return Err(e),
    }
    let slaves = format!("{sysfs_path}/slaves");
    let entries = match std::fs::read_dir(&slaves) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(errno_of(&e)),
    };
    let mut found_encrypted = false;
    for de in entries {
        let name = de
            .map_err(|e| errno_of(&e))?
            .file_name()
            .into_string()
            .map_err(|_name| Errno::EILSEQ)?;
        if !blockdev_is_encrypted(&format!("{slaves}/{name}"), depth_left - 1)? {
            return Ok(false);
        }
        found_encrypted = true;
    }
    Ok(found_encrypted)
}

fn devnum_is_encrypted(devt: Option<libc::dev_t>) -> Result<bool> {
    let Some(devt) = devt else { return Ok(false) };
    blockdev_is_encrypted(
        &format!("/sys/dev/block/{}:{}", libc::major(devt), libc::minor(devt)),
        10,
    )
}

/// Whether the file system is on an encrypted block device.
pub fn fd_is_encrypted(fd: BorrowedFd<'_>) -> Result<bool> {
    devnum_is_encrypted(get_block_device_fd(fd)?)
}

pub fn path_is_encrypted(path: &str) -> Result<bool> {
    devnum_is_encrypted(get_block_device(path)?)
}

fn sys_block_path(d: libc::dev_t, suffix: &str) -> String {
    format!("/sys/dev/block/{}{suffix}", format_devnum(d))
}

/// The disk a partition is on. Returns a whole disk as it is, and `ENODEV` for 0.
pub fn block_get_whole_disk(d: libc::dev_t) -> Result<libc::dev_t> {
    if libc::major(d) == 0 {
        return Err(Errno::ENODEV);
    }
    // Only what has a queue is a disk.
    let queue = |d| access(sys_block_path(d, "/queue").as_str(), AccessFlags::F_OK);
    match queue(d) {
        Ok(()) => return Ok(d),
        Err(Errno::ENOENT) => {}
        Err(e) => return Err(e),
    }
    access(sys_block_path(d, "/partition").as_str(), AccessFlags::F_OK)?;
    let disk = parse_devnum(&read_one_line_file(&sys_block_path(d, "/../dev"))?)?;
    queue(disk)?;
    Ok(disk)
}

/// The device right below a stacked one like LUKS, `ENOENT` if there is none. There can be several
/// if they are all on the same disk, as the data and hashes of dm-verity. Otherwise that is
/// `ENOTUNIQ`.
fn block_get_originating_one(d: libc::dev_t) -> Result<libc::dev_t> {
    let mut first: Option<(libc::dev_t, libc::dev_t)> = None;
    for de in std::fs::read_dir(sys_block_path(d, "/slaves")).map_err(|e| errno_of(&e))? {
        let dev = de.map_err(|e| errno_of(&e))?.path().join("dev");
        let Some(slave) = dev
            .to_str()
            .and_then(|p| read_one_line_file(p).ok())
            .and_then(|s| parse_devnum(&s).ok())
        else {
            continue;
        };
        let Ok(disk) = block_get_whole_disk(slave) else {
            continue;
        };
        match first {
            None => first = Some((slave, disk)),
            Some((_, first_disk)) if disk != first_disk => return Err(Errno::ENOTUNIQ),
            Some(_) => {}
        }
    }
    first.map(|(slave, _)| slave).ok_or(Errno::ENOENT)
}

/// The device below a stacked one, with `recursive` the lowest. `ENOENT` if it is not stacked.
pub fn block_get_originating(d: libc::dev_t, recursive: bool) -> Result<libc::dev_t> {
    let mut current = block_get_originating_one(d)?;
    if recursive {
        loop {
            match block_get_originating_one(current) {
                Ok(next) => current = next,
                Err(Errno::ENOENT) => break,
                Err(e) => return Err(e),
            }
        }
    }
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structures_have_the_size_of_the_request() {
        assert_eq!(
            size_of::<FsInfoArgs>(),
            (BTRFS_IOC_FS_INFO >> 16 & 0x3fff) as usize
        );
        assert_eq!(
            size_of::<DevInfoArgs>(),
            (BTRFS_IOC_DEV_INFO >> 16 & 0x3fff) as usize
        );
    }

    #[test]
    fn this_system() {
        assert_eq!(get_block_device("/proc"), Ok(None));
        assert_eq!(path_is_encrypted("/proc"), Ok(false));
        assert_eq!(get_block_device("/idontexist"), Err(Errno::ENOENT));
        for path in ["/", "/nix/store", "/home"] {
            match get_block_device(path) {
                Ok(Some(devt)) => {
                    assert!(
                        std::path::Path::new(&format!(
                            "/dev/block/{}:{}",
                            libc::major(devt),
                            libc::minor(devt)
                        ))
                        .exists()
                    );
                    path_is_encrypted(path).unwrap();
                }
                Ok(None) | Err(Errno::ENOENT | Errno::EACCES | Errno::EPERM | Errno::EUCLEAN) => {}
                Err(e) => panic!("{path}: {e}"),
            }
        }
    }
}
