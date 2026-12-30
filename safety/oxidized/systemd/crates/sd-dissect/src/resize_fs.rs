//! `src/shared/resize-fs.c`

use nix::sys::statfs::{self, FsType, fstatfs};
use sd_basic::ioctl::{PointerRequest, ioctl_ptr};
use sd_basic::{Errno, Result};
use std::os::fd::BorrowedFd;

const MIB: u64 = 1024 * 1024;
pub const BTRFS_MINIMAL_SIZE: u64 = 256 * MIB;
pub const XFS_MINIMAL_SIZE: u64 = 300 * MIB;
pub const EXT4_MINIMAL_SIZE: u64 = 32 * MIB;

// SAFETY: the number of blocks.
const EXT4_IOC_RESIZE_FS: PointerRequest<u64> = unsafe { PointerRequest::new(0x4008_6610) };
// SAFETY: the structure of btrfs.
const BTRFS_IOC_RESIZE: PointerRequest<BtrfsIoctlVolArgs> =
    unsafe { PointerRequest::new(0x5000_9403) };
// SAFETY: a structure of this size.
const XFS_IOC_FSGEOMETRY: PointerRequest<[u32; 64]> = unsafe { PointerRequest::new(0x8100_587E) };
// SAFETY: the structure of XFS.
const XFS_IOC_FSGROWFSDATA: PointerRequest<XfsGrowfsData> =
    unsafe { PointerRequest::new(0x4010_586E) };

#[repr(C)]
struct BtrfsIoctlVolArgs {
    fd: i64,
    name: [u8; 4088],
}

#[repr(C)]
struct XfsGrowfsData {
    newblocks: u64,
    imaxpct: u32,
}

/// Returns the new size, which is the next one down that the file system can have. `ERANGE` if the
/// file system cannot be that small, `EOPNOTSUPP` if it cannot be resized.
pub fn resize_fs(fd: BorrowedFd, sz: u64) -> Result<u64> {
    if sz == 0 || sz == u64::MAX {
        return Err(Errno::ERANGE);
    }
    let sfs = fstatfs(fd)?;
    let block_size = sfs.block_size() as u64;
    let magic = sfs.filesystem_type();
    if minimal_size_by_fs_magic(magic).is_some_and(|minimum| sz < minimum) {
        return Err(Errno::ERANGE);
    }
    match magic {
        statfs::EXT4_SUPER_MAGIC => {
            let mut u = sz / block_size;
            ioctl_ptr(fd, EXT4_IOC_RESIZE_FS, &mut u)?;
            Ok(u * block_size)
        }
        statfs::BTRFS_SUPER_MAGIC => {
            let sz = sz - sz % block_size;
            let mut args = BtrfsIoctlVolArgs {
                fd: 0,
                name: [0; 4088],
            };
            let text = sz.to_string();
            args.name[..text.len()].copy_from_slice(text.as_bytes());
            ioctl_ptr(fd, BTRFS_IOC_RESIZE, &mut args)?;
            Ok(sz)
        }
        statfs::XFS_SUPER_MAGIC => {
            // struct xfs_fsop_geom, of which the first field and the eighth are of interest.
            let mut geo = [0u32; 64];
            ioctl_ptr(fd, XFS_IOC_FSGEOMETRY, &mut geo)?;
            let block_size = u64::from(geo[0]);
            let mut d = XfsGrowfsData {
                newblocks: sz / block_size,
                imaxpct: geo[7],
            };
            ioctl_ptr(fd, XFS_IOC_FSGROWFSDATA, &mut d)?;
            Ok(d.newblocks * block_size)
        }
        _ => Err(Errno::EOPNOTSUPP),
    }
}

/// `None` where C has `UINT64_MAX`: not known.
pub fn minimal_size_by_fs_magic(magic: FsType) -> Option<u64> {
    match magic {
        statfs::EXT4_SUPER_MAGIC => Some(EXT4_MINIMAL_SIZE),
        statfs::XFS_SUPER_MAGIC => Some(XFS_MINIMAL_SIZE),
        statfs::BTRFS_SUPER_MAGIC => Some(BTRFS_MINIMAL_SIZE),
        _ => None,
    }
}

pub fn minimal_size_by_fs_name(name: &str) -> Option<u64> {
    match name {
        "ext4" => Some(EXT4_MINIMAL_SIZE),
        "xfs" => Some(XFS_MINIMAL_SIZE),
        "btrfs" => Some(BTRFS_MINIMAL_SIZE),
        _ => None,
    }
}

/// The only file system that can online shrink *and* grow.
pub fn fs_can_online_shrink_and_grow(magic: FsType) -> bool {
    magic == statfs::BTRFS_SUPER_MAGIC
}
