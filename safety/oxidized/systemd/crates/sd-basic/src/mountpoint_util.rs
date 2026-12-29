use crate::chase::ChaseFlags;
use crate::errno::{errno_is_not_supported, errno_is_privilege, errno_of};
use crate::fd_util::{AT_FDCWD, format_proc_fd_path, is_fdroot};
use crate::filesystems::{FilesystemGroup, filesystem_set};
use crate::fs_util::at_flags_normalize_nofollow;
use crate::missing_syscall::{
    FSOPEN_CLOEXEC, MountAttr, fsconfig_set, fsconfig_set_fd, fsopen, mount_setattr,
};
use crate::path_util::{empty_or_root, path_equal, path_startswith_set};
use crate::stat_util::{
    STATX_ATTR_MOUNT_ROOT, STATX_MNT_ID_UNIQUE, StatxRequest, proc_mounted, statx_inode_same,
    xstatx, xstatx_full,
};
use crate::{Errno, Result};
use nix::fcntl::OFlag;
use nix::mount::MsFlags;
use nix::sys::stat::Mode;
use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::sync::OnceLock;

/// 4 MB should be enough for /dev itself, since device nodes and symlinks do not take up any.
pub const TMPFS_LIMITS_DEV: &str = ",size=4m";
/// For /dev in private namespaces.
pub const TMPFS_LIMITS_PRIVATE_DEV: &str = ",size=4m,nr_inodes=64k";
pub const TMPFS_LIMITS_EMPTY_OR_ALMOST: &str = ",size=4m,nr_inodes=1k";
pub const TMPFS_LIMITS_SYS: &str = TMPFS_LIMITS_EMPTY_OR_ALMOST;
/// 20% has to suffice for reexecuting PID 1 with 256 MB of memory, which needs 16 MB free.
pub const TMPFS_LIMITS_RUN: &str = ",size=20%,nr_inodes=800k";
pub const NESTED_TMPFS_LIMITS: &str = ",size=10%,nr_inodes=400k";
pub const TMPFS_LIMITS_VAR: &str = ",size=25%,nr_inodes=1m";
pub const TMPFS_LIMITS_ROOTFS: &str = TMPFS_LIMITS_VAR;
pub const TMPFS_LIMITS_VOLATILE_STATE: &str = TMPFS_LIMITS_VAR;

/// MAX_HANDLE_SZ as it was in the first kernel with the system call. Such a kernel refuses larger
/// sizes, and larger handles are dealt with anyway.
const ORIGINAL_MAX_HANDLE_SZ: usize = 128;

const AT_HANDLE_FID: i32 = 0x200;
const AT_HANDLE_MNT_ID_UNIQUE: i32 = 0x001;

/// False for errors that are due to the context: no support in the file system, seccomp, a mount
/// point that was not triggered yet, or general flakiness.
pub fn is_name_to_handle_at_fatal_error(e: Errno) -> bool {
    !(errno_is_not_supported(e)
        || errno_is_privilege(e)
        || matches!(e, Errno::EOVERFLOW | Errno::EINVAL))
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileHandle {
    pub handle_type: i32,
    pub bytes: Vec<u8>,
}

/// Which mount ID to return along with a file handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountId {
    /// The one that is reused after unmounting.
    Old,
    /// `EUNATCH` if the kernel has none.
    Unique,
    /// The unique one if there is one, the old one otherwise.
    PreferUnique,
}

#[derive(Clone, Debug)]
pub struct NameToHandle {
    pub handle: FileHandle,
    pub mnt_id: Option<i32>,
    pub unique_mnt_id: Option<u64>,
}

pub fn name_to_handle_at_loop(
    fd: BorrowedFd,
    path: &str,
    kind: MountId,
    flags: i32,
) -> Result<NameToHandle> {
    let flags = flags
        | if path.is_empty() {
            libc::AT_EMPTY_PATH
        } else {
            0
        };
    let c_path = CString::new(path).map_err(|_e| Errno::EINVAL)?;
    let mut n = ORIGINAL_MAX_HANDLE_SZ;
    // struct file_handle: handle_bytes, handle_type, and then the handle itself.
    loop {
        let mut h = vec![0u32; 2 + n.div_ceil(4)];
        h[0] = n as u32;
        let mut mnt_id = 0u64;
        let mut call = |flags: i32| -> Result {
            // SAFETY: the buffer has the size it says it has, and the kernel writes to the mount
            // ID either 4 or 8 bytes.
            let r = unsafe {
                libc::syscall(
                    libc::SYS_name_to_handle_at,
                    fd.as_raw_fd(),
                    c_path.as_ptr(),
                    h.as_mut_ptr(),
                    &raw mut mnt_id,
                    flags,
                )
            };
            Errno::result(r).map(drop)
        };

        let mut r = Err(Errno::EINVAL);
        let mut unique = false;
        if kind != MountId::Old {
            r = call(flags | AT_HANDLE_MNT_ID_UNIQUE);
            unique = r.is_ok();
        }
        if r == Err(Errno::EINVAL) {
            r = call(flags);
        }
        match r {
            Ok(()) => {
                let bytes: Vec<u8> = h[2..]
                    .iter()
                    .flat_map(|w| w.to_ne_bytes())
                    .take(h[0] as usize)
                    .collect();
                let handle = FileHandle {
                    handle_type: h[1] as i32,
                    bytes,
                };
                if unique {
                    return Ok(NameToHandle {
                        handle,
                        mnt_id: None,
                        unique_mnt_id: Some(mnt_id),
                    });
                }
                if kind != MountId::Old {
                    // statx() learned about unique IDs earlier than name_to_handle_at().
                    let statx_flags = at_flags_normalize_nofollow(
                        flags & (libc::AT_SYMLINK_FOLLOW | libc::AT_EMPTY_PATH),
                    ) | libc::AT_STATX_DONT_SYNC;
                    match xstatx(fd, path, statx_flags, STATX_MNT_ID_UNIQUE) {
                        Ok(sx) => {
                            return Ok(NameToHandle {
                                handle,
                                mnt_id: None,
                                unique_mnt_id: Some(sx.stx_mnt_id),
                            });
                        }
                        Err(Errno::EUNATCH) if kind == MountId::PreferUnique => {}
                        Err(e) => return Err(e),
                    }
                }
                let b = mnt_id.to_ne_bytes();
                let mnt_id = i32::from_ne_bytes([b[0], b[1], b[2], b[3]]);
                return Ok(NameToHandle {
                    handle,
                    mnt_id: Some(mnt_id),
                    unique_mnt_id: None,
                });
            }
            Err(Errno::EOVERFLOW) => {}
            Err(e) => return Err(e),
        }

        // Without a larger size this is about something else, e.g. an untriggered automount.
        if h[0] as usize <= n {
            return Err(Errno::EOVERFLOW);
        }
        n = h[0] as usize;
    }
}

/// With `AT_HANDLE_FID` if the kernel knows about it, which makes it work on more file systems.
pub fn name_to_handle_at_try_fid(
    fd: BorrowedFd,
    path: &str,
    kind: MountId,
    flags: i32,
) -> Result<NameToHandle> {
    match name_to_handle_at_loop(fd, path, kind, flags | AT_HANDLE_FID) {
        Err(e) if !is_name_to_handle_at_fatal_error(e) => {
            name_to_handle_at_loop(fd, path, kind, flags & !AT_HANDLE_FID)
        }
        r => r,
    }
}

/// The first 64 bits of the file handle, which for cgroups is their ID.
pub fn name_to_handle_at_u64(fd: BorrowedFd, path: &str) -> Result<u64> {
    let h = name_to_handle_at_loop(fd, path, MountId::Old, 0)?.handle;
    let bytes = h.bytes.first_chunk().ok_or(Errno::EBADMSG)?;
    Ok(u64::from_ne_bytes(*bytes))
}

pub fn path_to_handle_u64(path: &str) -> Result<u64> {
    name_to_handle_at_u64(AT_FDCWD, path)
}

pub fn fd_to_handle_u64(fd: BorrowedFd) -> Result<u64> {
    name_to_handle_at_u64(fd, "")
}

/// `flags` is `AT_SYMLINK_FOLLOW` or 0.
pub fn is_mount_point_at(dir_fd: BorrowedFd, path: &str, flags: i32) -> Result<bool> {
    if path_equal(path, "/") || (path.is_empty() && is_fdroot(dir_fd)) {
        return Ok(true);
    }

    // Mounts are a local concept: neither trigger automounts nor go to the network for this.
    let request = StatxRequest {
        mandatory_mask: libc::STATX_TYPE | libc::STATX_INO,
        mandatory_attributes: STATX_ATTR_MOUNT_ROOT,
        ..Default::default()
    };
    let flags =
        at_flags_normalize_nofollow(flags) | libc::AT_NO_AUTOMOUNT | libc::AT_STATX_DONT_SYNC;
    let (sx, _) = xstatx_full(dir_fd, path, flags, request)?;
    if sx.stx_attributes & STATX_ATTR_MOUNT_ROOT != 0 {
        return Ok(true);
    }

    // In a chroot the root may not be a mount point, but it counts as one, however it is spelled.
    let root = xstatx(
        AT_FDCWD,
        "/",
        libc::AT_STATX_DONT_SYNC,
        libc::STATX_TYPE | libc::STATX_INO,
    )?;
    Ok(statx_inode_same(&sx, &root))
}

/// `flags` is `AT_SYMLINK_FOLLOW` or 0.
pub fn path_is_mount_point_full(path: &str, root: Option<&str>, flags: i32) -> Result<bool> {
    if empty_or_root(root) {
        return is_mount_point_at(AT_FDCWD, path, flags);
    }
    let chase_flags = if flags & libc::AT_SYMLINK_FOLLOW != 0 {
        ChaseFlags::empty()
    } else {
        ChaseFlags::NOFOLLOW
    };
    let fd = crate::chase::chase_fd(path, root, chase_flags)?;
    is_mount_point_at(fd.as_fd(), "", flags)
}

pub fn path_is_mount_point(path: &str) -> Result<bool> {
    path_is_mount_point_full(path, None, 0)
}

fn path_get_mnt_id_at_internal(dir_fd: BorrowedFd, path: &str, mask: u32) -> Result<u64> {
    let flags = libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT | libc::AT_STATX_DONT_SYNC;
    Ok(xstatx(dir_fd, path, flags, mask)?.stx_mnt_id)
}

pub fn path_get_mnt_id_at(dir_fd: BorrowedFd, path: &str) -> Result<i32> {
    Ok(path_get_mnt_id_at_internal(dir_fd, path, libc::STATX_MNT_ID)? as i32)
}

pub fn path_get_mnt_id(path: &str) -> Result<i32> {
    path_get_mnt_id_at(AT_FDCWD, path)
}

pub fn path_get_unique_mnt_id_at(dir_fd: BorrowedFd, path: &str) -> Result<u64> {
    path_get_mnt_id_at_internal(dir_fd, path, STATX_MNT_ID_UNIQUE)
}

pub fn fstype_is_network(fstype: &str) -> bool {
    let fstype = fstype.strip_prefix("fuse.").unwrap_or(fstype);
    filesystem_set(FilesystemGroup::Network)
        .value
        .contains(&fstype)
        || matches!(fstype, "davfs" | "glusterfs" | "lustre" | "sshfs")
}

/// Whether quotacheck or quotaon may be needed for it.
pub fn fstype_needs_quota(fstype: &str) -> bool {
    matches!(
        fstype,
        "ext2" | "ext3" | "ext4" | "reiserfs" | "jfs" | "f2fs"
    )
}

/// Whether it does quotas without the help of external services.
pub fn fstype_has_internal_quota(fstype: &str) -> bool {
    matches!(fstype, "xfs" | "gfs2" | "ocfs2" | "btrfs")
}

pub fn fstype_is_api_vfs(fstype: &str) -> bool {
    use FilesystemGroup as G;
    [G::BasicApi, G::AuxiliaryApi, G::PrivilegedApi, G::Temporary]
        .iter()
        .any(|g| filesystem_set(*g).value.contains(&fstype))
        || matches!(fstype, "autofs" | "cpuset")
}

pub fn fstype_is_blockdev_backed(fstype: &str) -> bool {
    let fstype = fstype.strip_prefix("fuse.").unwrap_or(fstype);
    !matches!(fstype, "9p" | "overlay") && !fstype_is_network(fstype) && !fstype_is_api_vfs(fstype)
}

pub fn fstype_is_ro(fstype: &str) -> bool {
    matches!(
        fstype,
        "DM_verity_hash" | "cramfs" | "erofs" | "iso9660" | "squashfs"
    )
}

// The known answers in the following functions avoid asking the kernel, which may load modules.

pub fn fstype_can_discard(fstype: &str) -> bool {
    matches!(fstype, "btrfs" | "f2fs" | "ext4" | "vfat" | "xfs")
        || mount_option_supported(fstype, "discard", None) == Ok(true)
}

pub fn fstype_norecovery_option(fstype: &str) -> Option<&'static str> {
    if matches!(fstype, "ext3" | "ext4" | "xfs") {
        return Some("norecovery");
    }
    // Replaces "norecovery" since Linux 6.8.
    if fstype == "btrfs" {
        match mount_option_supported(fstype, "rescue=nologreplay", None) {
            Ok(true) => return Some("rescue=nologreplay"),
            Ok(false) => {}
            Err(e @ Errno::EAGAIN) => {
                log_debug_errno!(
                    e,
                    "Failed to check for btrfs 'rescue=nologreplay' option, assuming old kernel with 'norecovery'"
                );
                return Some("norecovery");
            }
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to check for btrfs 'rescue=nologreplay' option, assuming it is not supported"
                );
            }
        }
    }
    (mount_option_supported(fstype, "norecovery", None) == Ok(true)).then_some("norecovery")
}

pub fn fstype_can_fmask_dmask(fstype: &str) -> bool {
    let supported = |key, value| mount_option_supported(fstype, key, Some(value)) == Ok(true);
    fstype == "vfat" || (supported("fmask", "0177") && supported("dmask", "0077"))
}

/// False only for what surely cannot store owners.
pub fn fstype_can_ownership(fstype: &str) -> bool {
    !matches!(
        fstype,
        "adfs" | "exfat" | "fat" | "hfs" | "hpfs" | "msdos" | "ntfs" | "vfat"
    )
}

/// Whether uid= and gid= mount options set the owner of everything in it. The kernel cannot be
/// asked, since for some file systems they are only about the root directory.
pub fn fstype_can_uid_gid(fstype: &str) -> bool {
    matches!(
        fstype,
        "adfs" | "exfat" | "fat" | "hfs" | "hpfs" | "iso9660" | "msdos" | "ntfs" | "vfat"
    )
}

pub fn dev_is_devtmpfs() -> Result<bool> {
    let mount_id = path_get_mnt_id("/dev")?;
    let mountinfo = match std::fs::read("/proc/self/mountinfo") {
        Err(e) if errno_of(&e) == Errno::ENOENT => {
            return Err(if proc_mounted() == Ok(true) {
                Errno::ENOENT
            } else {
                Errno::ENOSYS
            });
        }
        r => r.map_err(|e| errno_of(&e))?,
    };
    Ok(String::from_utf8_lossy(&mountinfo).lines().any(|line| {
        let id = line.split(' ').next().and_then(|s| s.parse().ok());
        id == Some(mount_id)
            && line
                .split_once(" - ")
                .is_some_and(|(_, e)| e.starts_with("devtmpfs"))
    }))
}

fn mount_fd(
    source: Option<&str>,
    target_fd: BorrowedFd,
    filesystemtype: Option<&str>,
    mountflags: MsFlags,
    data: Option<&str>,
) -> Result {
    match nix::mount::mount(
        source,
        format_proc_fd_path(target_fd).as_str(),
        filesystemtype,
        mountflags,
        data,
    ) {
        // Either the source is missing or /proc/ is not mounted.
        Err(Errno::ENOENT) if proc_mounted() == Ok(false) => Err(Errno::ENOSYS),
        r => r,
    }
}

/// Does not follow a symlink as the last component of the target. Needs /proc/.
pub fn mount_nofollow(
    source: Option<&str>,
    target: &str,
    filesystemtype: Option<&str>,
    mountflags: MsFlags,
    data: Option<&str>,
) -> Result {
    let fd = nix::fcntl::open(
        target,
        OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
        Mode::empty(),
    )?;
    mount_fd(source, fd.as_fd(), filesystemtype, mountflags, data)
}

pub fn mount_propagation_flag_to_string(flags: MsFlags) -> Option<&'static str> {
    match flags & (MsFlags::MS_SHARED | MsFlags::MS_SLAVE | MsFlags::MS_PRIVATE) {
        f if f.is_empty() => Some(""),
        MsFlags::MS_SHARED => Some("shared"),
        MsFlags::MS_SLAVE => Some("slave"),
        MsFlags::MS_PRIVATE => Some("private"),
        _ => None,
    }
}

pub fn mount_propagation_flag_from_string(name: &str) -> Result<MsFlags> {
    match name {
        "" => Ok(MsFlags::empty()),
        "shared" => Ok(MsFlags::MS_SHARED),
        "slave" => Ok(MsFlags::MS_SLAVE),
        "private" => Ok(MsFlags::MS_PRIVATE),
        _ => Err(Errno::EINVAL),
    }
}

pub fn mount_propagation_flag_is_valid(flag: MsFlags) -> bool {
    flag.is_empty()
        || matches!(
            flag,
            MsFlags::MS_SHARED | MsFlags::MS_PRIVATE | MsFlags::MS_SLAVE
        )
}

pub fn mount_new_api_supported() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    // The newest call among the ones we use. The bad flags make it fail, as a change of nothing succeeds.
    *CACHED.get_or_init(|| {
        mount_setattr(AT_FDCWD, "", u32::MAX, &MountAttr::default())
            .is_err_and(|e| !errno_is_not_supported(e))
    })
}

/// `EAGAIN` if there is no way to tell.
pub fn mount_option_supported(fstype: &str, key: &str, value: Option<&str>) -> Result<bool> {
    let fd = fsopen(fstype, FSOPEN_CLOEXEC).map_err(|e| {
        if e == Errno::ENODEV {
            log_debug_errno_field!(
                Errno::ENODEV,
                "Kernel does not support file system type '{fstype}'."
            );
            e
        } else {
            log_debug_errno!(e, "Failed to open superblock context for '{fstype}'")
        }
    })?;
    let fd = fd.as_fd();

    // Setting an option never fails for file systems that were not converted to the new API yet.
    // Setting a descriptor does, with EOPNOTSUPP.
    match fsconfig_set_fd(fd, "adefinitelynotexistingmountoption", fd) {
        Err(Errno::EINVAL) => {}
        Err(Errno::EOPNOTSUPP) => return Err(Errno::EAGAIN),
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to check if file system '{fstype}' has been converted to new mount API"
            ));
        }
        Ok(()) => {
            log_debug!("FSCONFIG_SET_FD worked unexpectedly for '{fstype}', whoa!");
            return Err(Errno::EAGAIN);
        }
    }

    match fsconfig_set(fd, key, value) {
        Ok(()) => Ok(true),
        Err(Errno::EINVAL) => Ok(false),
        Err(e) => {
            let (eq, value) = value.map_or(("", ""), |v| ("=", v));
            Err(log_debug_errno!(
                e,
                "Failed to set '{key}{eq}{value}' on '{fstype}' superblock context"
            ))
        }
    }
}

pub fn path_below_api_vfs(p: &str) -> bool {
    path_startswith_set(p, &["/dev", "/sys", "/proc"]).is_some()
}

#[cfg(test)]
#[path = "tests/mountpoint_util.rs"]
mod tests;
