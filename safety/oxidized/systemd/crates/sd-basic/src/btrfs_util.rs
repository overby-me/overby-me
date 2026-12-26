//! WARNING: only invoke btrfs ioctls on descriptors of regular files or directories, or of what is
//! known to be on btrfs. Some device drivers use the same numbers for something else entirely.

use crate::blockdev_util::btrfs_get_block_device_at;
use crate::chase::{ChaseFlags, chase_and_openat_full};
use crate::chattr_util::{FS_COMPR_FL, FS_IMMUTABLE_FL, FS_NOCOW_FL, chattr_at, read_attr_fd};
use crate::copy::{
    CopyFlags, CopyProgressBytes, CopyProgressPath, CopyTreeOptions, copy_directory_at_full,
};
use crate::errno::{errno_is_fs_write_refused, errno_is_not_supported};
use crate::fd_util::{AT_FDCWD, XAT_FDROOT, fd_reopen_condition};
use crate::filesystems::BTRFS_SUPER_MAGIC;
use crate::fs_util::{xopenat, xopenat_lock};
use crate::id128::Id128;
use crate::lock_util::LockType;
use crate::path_util::{
    filename_is_valid, path_extract_directory, path_extract_filename, path_join,
};
use crate::rm_rf::{RemoveFlags, rm_rf_at};
use crate::stat_util::{FileStat, fd_is_fs_type, fd_verify_regular, is_fs_type_at, xfstatat};
use crate::time::{USEC_PER_SEC, Usec};
use crate::umask_util::UmaskGuard;
use crate::{Errno, Result};
use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fstat, mkdirat};
use nix::unistd::{UnlinkatFlags, unlinkat};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

const BTRFS_SUBVOL_NAME_MAX: usize = 255;
const BTRFS_PATH_NAME_MAX: usize = 4087;
const BTRFS_FIRST_FREE_OBJECTID: u64 = 256;
const BTRFS_SUBVOL_RDONLY: u64 = 1 << 1;
/// The same in the root item, which is what [`btrfs_subvol_get_info_fd`] gets. Upstream looks at the wrong one there, and takes
/// every subvolume for writable.
const BTRFS_ROOT_SUBVOL_RDONLY: u64 = 1 << 0;

const WRITE: u32 = 1;
const READ: u32 = 2;

/// The request with this number, `dir` being `WRITE` if the kernel reads the structure, `READ` if it
/// writes it.
fn btrfs_ioctl<T>(fd: BorrowedFd, dir: u32, nr: u32, args: &mut T) -> Result<i32> {
    let request = dir << 30 | (size_of::<T>() as u32) << 16 | 0x94 << 8 | nr;
    // SAFETY: the structure has the size that the request encodes, and outlives the call.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), request as _, std::ptr::from_mut(args)) })
}

fn verify_btrfs(fd: BorrowedFd) -> Result {
    if fd_is_fs_type(fd, BTRFS_SUPER_MAGIC)? {
        Ok(())
    } else {
        Err(Errno::ENOTTY)
    }
}

/// Until the terminating NUL.
fn from_c_chars(bytes: &[u8]) -> Result<&str> {
    let s = bytes.split(|b| *b == 0).next().unwrap_or_default();
    std::str::from_utf8(s).map_err(|_e| Errno::EILSEQ)
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct BtrfsSubvolFlags: u32 {
        const RO = 1 << 0;
        const NODATACOW = 1 << 1;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct BtrfsSnapshotFlags: u32 {
        /// Copy the source if it is not a subvolume.
        const FALLBACK_COPY = 1 << 0;
        const READ_ONLY = 1 << 1;
        const RECURSIVE = 1 << 2;
        /// Set up quota groups like those of the source.
        const QUOTA = 1 << 3;
        /// Copy to a directory if there are no subvolumes at the destination.
        const FALLBACK_DIRECTORY = 1 << 4;
        /// Make such a directory immutable if it is to be read-only.
        const FALLBACK_IMMUTABLE = 1 << 5;
        /// `EINTR` if there is a SIGINT, which the caller has to block.
        const SIGINT = 1 << 6;
        const SIGTERM = 1 << 7;
        /// Return the snapshot with an exclusive lock.
        const LOCK_BSD = 1 << 8;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct BtrfsRemoveFlags: u32 {
        const RECURSIVE = 1 << 0;
        /// Without effect, as in upstream, where quota groups always go with their subvolume.
        const QUOTA = 1 << 1;
    }
}

#[repr(C)]
struct BtrfsIoctlVolArgs {
    fd: i64,
    name: [u8; BTRFS_PATH_NAME_MAX + 1],
}

impl BtrfsIoctlVolArgs {
    fn new(fd: i64, name: &str) -> Self {
        let mut args = Self {
            fd,
            name: [0; BTRFS_PATH_NAME_MAX + 1],
        };
        args.name[..name.len()].copy_from_slice(name.as_bytes());
        args
    }
}

pub fn btrfs_validate_subvolume_name(name: &str) -> Result {
    if !filename_is_valid(name) {
        return Err(Errno::EINVAL);
    }
    if name.len() > BTRFS_SUBVOL_NAME_MAX {
        Err(Errno::E2BIG)
    } else {
        Ok(())
    }
}

/// The directory a subvolume is in, and its name.
fn split_subvolume_path(path: &str) -> Result<(String, String)> {
    let subvolume = path_extract_filename(path)?;
    btrfs_validate_subvolume_name(&subvolume)?;
    let parent = match path_extract_directory(path) {
        Err(Errno::EDESTADDRREQ) => ".".into(),
        r => r?,
    };
    Ok((parent, subvolume))
}

pub fn btrfs_subvol_make(dir_fd: BorrowedFd, path: &str) -> Result {
    let (parent, subvolume) = split_subvolume_path(path)?;
    let fd = xopenat(
        dir_fd,
        &parent,
        OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC,
    )?;
    btrfs_ioctl(
        fd.as_fd(),
        WRITE,
        14,
        &mut BtrfsIoctlVolArgs::new(0, &subvolume),
    )
    .map(drop)
}

/// Makes a directory where there are no subvolumes. Returns whether it is one.
pub fn btrfs_subvol_make_fallback(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
) -> Result<bool> {
    // Like mkdir(), i.e. subject to the umask.
    let r = {
        let guard = UmaskGuard::new(!mode & 0o777);
        let _combined = UmaskGuard::new((guard.saved() | !mode) & 0o777);
        btrfs_subvol_make(dir_fd, path)
    };
    match r {
        Ok(()) => Ok(true),
        Err(e) if errno_is_not_supported(e) => {
            mkdirat(dir_fd, path, Mode::from_bits_truncate(mode)).map(|()| false)
        }
        Err(e) => Err(e),
    }
}

/// To be certain check the file system as well: all subvolumes have this inode number.
pub fn btrfs_might_be_subvol(st: &FileStat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR && st.st_ino == BTRFS_FIRST_FREE_OBJECTID
}

pub fn btrfs_is_subvol_at(dir_fd: BorrowedFd, path: &str) -> Result<bool> {
    Ok(btrfs_might_be_subvol(&xfstatat(dir_fd, path, true)?)
        && is_fs_type_at(dir_fd, path, BTRFS_SUPER_MAGIC)?)
}

pub fn btrfs_is_subvol_fd(fd: BorrowedFd) -> Result<bool> {
    btrfs_is_subvol_at(fd, "")
}

pub fn btrfs_is_subvol(path: &str) -> Result<bool> {
    btrfs_is_subvol_at(AT_FDCWD, path)
}

fn subvol_flags(fd: BorrowedFd) -> Result<u64> {
    if !btrfs_might_be_subvol(&fstat(fd)?) {
        return Err(Errno::EINVAL);
    }
    let mut flags = 0u64;
    btrfs_ioctl(fd, READ, 25, &mut flags)?;
    Ok(flags)
}

pub fn btrfs_subvol_get_read_only_fd(fd: BorrowedFd) -> Result<bool> {
    Ok(subvol_flags(fd)? & BTRFS_SUBVOL_RDONLY != 0)
}

pub fn btrfs_subvol_set_read_only_at(dir_fd: BorrowedFd, path: &str, read_only: bool) -> Result {
    let flags = OFlag::O_RDONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let fd = xopenat(dir_fd, path, flags)?;
    let old = subvol_flags(fd.as_fd())?;
    let mut new = if read_only {
        old | BTRFS_SUBVOL_RDONLY
    } else {
        old & !BTRFS_SUBVOL_RDONLY
    };
    if old == new {
        return Ok(());
    }
    btrfs_ioctl(fd.as_fd(), WRITE, 26, &mut new).map(drop)
}

pub fn btrfs_subvol_set_read_only_fd(fd: BorrowedFd, read_only: bool) -> Result {
    btrfs_subvol_set_read_only_at(fd, "", read_only)
}

pub fn btrfs_subvol_set_read_only(path: &str, read_only: bool) -> Result {
    btrfs_subvol_set_read_only_at(AT_FDCWD, path, read_only)
}

/// `None` if there are several, `ENOTTY` if this is not btrfs.
pub fn btrfs_get_block_device(path: &str) -> Result<Option<libc::dev_t>> {
    btrfs_get_block_device_at(AT_FDCWD, path)
}

/// For an `EUCLEAN` of the functions that look for the device. Returns it.
pub fn btrfs_log_dev_root(level: i32, ret: Errno, p: &str) -> Errno {
    log_full_errno_field!(
        level,
        ret,
        "File system behind {p} is reported by btrfs to be backed by pseudo-device /dev/root, which is not a valid userspace accessible device node. \
         Cannot determine correct backing block device."
    )
}

/// The subvolume that the file or directory is in.
pub fn btrfs_subvol_get_id_fd(fd: BorrowedFd) -> Result<u64> {
    #[repr(C)]
    struct Args {
        treeid: u64,
        objectid: u64,
        name: [u8; 4080],
    }
    verify_btrfs(fd)?;
    let mut args = Args {
        treeid: 0,
        objectid: BTRFS_FIRST_FREE_OBJECTID,
        name: [0; 4080],
    };
    btrfs_ioctl(fd, READ | WRITE, 18, &mut args)?;
    Ok(args.treeid)
}

/// The IDs of the subvolumes directly below this one, and of the directories they are in. Does not
/// need privileges, unlike `BTRFS_IOC_TREE_SEARCH`.
fn child_subvolumes(fd: BorrowedFd) -> Result<Vec<(u64, u64)>> {
    #[repr(C)]
    struct Args {
        min_treeid: u64,
        rootref: [(u64, u64); 255],
        num_items: u8,
        align: [u8; 7],
    }
    let mut children = Vec::new();
    let mut args = Args {
        min_treeid: 0,
        rootref: [(0, 0); 255],
        num_items: 0,
        align: [0; 7],
    };
    loop {
        let r = btrfs_ioctl(fd, READ | WRITE, 61, &mut args);
        if !matches!(r, Ok(_) | Err(Errno::EOVERFLOW)) {
            r?;
        }
        children.extend_from_slice(&args.rootref[..args.num_items.into()]);
        // With this error there are more, and min_treeid is where to go on.
        if r.is_ok() {
            return Ok(children);
        }
    }
}

/// The directory of a subvolume below this one, empty if that is ours, and its name.
fn child_subvolume_path(fd: BorrowedFd, (treeid, dirid): (u64, u64)) -> Result<(String, String)> {
    #[repr(C)]
    struct Args {
        dirid: u64,
        treeid: u64,
        name: [u8; 256],
        path: [u8; 3824],
    }
    let mut args = Args {
        dirid,
        treeid,
        name: [0; 256],
        path: [0; 3824],
    };
    btrfs_ioctl(fd, READ | WRITE, 62, &mut args)?;
    Ok((
        from_c_chars(&args.path)?.into(),
        from_c_chars(&args.name)?.into(),
    ))
}

fn open_subdirectory(fd: BorrowedFd, path: &str) -> Result<OwnedFd> {
    let flags = OFlag::O_RDONLY
        | OFlag::O_NOCTTY
        | OFlag::O_CLOEXEC
        | OFlag::O_DIRECTORY
        | OFlag::O_NOFOLLOW;
    nix::fcntl::openat(fd, path, flags, Mode::empty())
}

/// The last component, and the directory it is in, opened for reading, since ioctls need that.
fn open_parent(dir_fd: BorrowedFd, path: &str) -> Result<(String, OwnedFd)> {
    let flags = ChaseFlags::PARENT | ChaseFlags::EXTRACT_FILENAME;
    chase_and_openat_full(XAT_FDROOT, dir_fd, path, flags, OFlag::O_CLOEXEC)
}

/// Removes a subvolume with everything in it. `ENOTTY` if it is none, and unless `RECURSIVE` is
/// given `ENOTEMPTY` if there are others below it. What may not be removed is left writable, so that
/// it can be emptied like a directory.
pub fn btrfs_subvol_remove_at(dir_fd: BorrowedFd, path: &str, flags: BtrfsRemoveFlags) -> Result {
    let (subvolume, fd) = open_parent(dir_fd, path)?;
    btrfs_validate_subvolume_name(&subvolume)?;
    subvol_remove_children(fd.as_fd(), &subvolume, None, flags)
}

pub fn btrfs_subvol_remove(path: &str, flags: BtrfsRemoveFlags) -> Result {
    btrfs_subvol_remove_at(AT_FDCWD, path, flags)
}

fn subvol_remove_children(
    fd: BorrowedFd,
    subvolume: &str,
    id: Option<u64>,
    flags: BtrfsRemoveFlags,
) -> Result {
    let subvol_fd = open_subdirectory(fd, subvolume)?;
    let subvol_fd = subvol_fd.as_fd();
    // Tell this apart from the lack of privileges, which is what the ioctl would complain about first.
    if !btrfs_is_subvol_fd(subvol_fd)? {
        return Err(Errno::ENOTTY);
    }
    let id = match id {
        Some(id) => id,
        None => btrfs_subvol_get_id_fd(subvol_fd)?,
    };
    // Anybody may do this with an empty one.
    if unlinkat(fd, subvolume, UnlinkatFlags::RemoveDir).is_err() {
        destroy_subvolume(fd, subvolume, subvol_fd, flags)?;
    }
    // The quota group of a subvolume has the same ID. There may be none.
    let _ = btrfs_qgroup_destroy_recursive(fd, id);
    Ok(())
}

fn destroy_subvolume(
    fd: BorrowedFd,
    subvolume: &str,
    subvol_fd: BorrowedFd,
    flags: BtrfsRemoveFlags,
) -> Result {
    let destroy =
        || btrfs_ioctl(fd, WRITE, 15, &mut BtrfsIoctlVolArgs::new(0, subvolume)).map(drop);
    let mut r = destroy();
    // Without privileges a read-only subvolume cannot be removed, but its owner may change that.
    let mut made_writable = false;
    if r.is_err_and(errno_is_fs_write_refused) && btrfs_subvol_get_read_only_fd(subvol_fd)? {
        btrfs_subvol_set_read_only_fd(subvol_fd, false)?;
        made_writable = true;
        r = destroy();
    }
    if r != Err(Errno::ENOTEMPTY) || !flags.contains(BtrfsRemoveFlags::RECURSIVE) {
        return r;
    }
    for child in child_subvolumes(subvol_fd)? {
        let (path, name) = child_subvolume_path(subvol_fd, child)?;
        if !made_writable {
            btrfs_subvol_set_read_only_fd(subvol_fd, false)?;
            made_writable = true;
        }
        if path.is_empty() {
            subvol_remove_children(subvol_fd, &name, Some(child.0), flags)?;
        } else {
            subvol_remove_children(
                open_subdirectory(subvol_fd, &path)?.as_fd(),
                &name,
                Some(child.0),
                flags,
            )?;
        }
    }
    destroy()
}

/// Returns the snapshot if it is to be locked. `EISDIR` if the source is not a subvolume, unless
/// there is a fallback.
pub fn btrfs_subvol_snapshot_at(
    dir_fdf: BorrowedFd,
    from: &str,
    dir_fdt: BorrowedFd,
    to: &str,
    flags: BtrfsSnapshotFlags,
) -> Result<Option<OwnedFd>> {
    btrfs_subvol_snapshot_at_full(dir_fdf, from, dir_fdt, to, flags, None, None)
}

/// With callbacks for the progress of copying, should it come to that.
pub fn btrfs_subvol_snapshot_at_full<'a>(
    dir_fdf: BorrowedFd,
    from: &str,
    dir_fdt: BorrowedFd,
    to: &str,
    flags: BtrfsSnapshotFlags,
    progress_path: Option<&'a mut CopyProgressPath<'a>>,
    progress_bytes: Option<&'a mut CopyProgressBytes<'a>>,
) -> Result<Option<OwnedFd>> {
    use BtrfsSnapshotFlags as F;
    let open_flags = OFlag::O_RDONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let old_fd = xopenat(dir_fdf, from, open_flags)?;
    let (subvolume, new_fd) = open_parent(dir_fdt, to)?;
    let new_fd = new_fd.as_fd();
    btrfs_validate_subvolume_name(&subvolume)?;
    if btrfs_is_subvol_at(dir_fdf, from)? {
        return subvol_snapshot_children(old_fd.as_fd(), new_fd, &subvolume, None, flags);
    }
    if !flags.contains(F::FALLBACK_COPY) {
        return Err(Errno::EISDIR);
    }

    let mut plain_directory = false;
    match btrfs_subvol_make(new_fd, &subvolume) {
        Err(e) if errno_is_not_supported(e) && flags.contains(F::FALLBACK_DIRECTORY) => {
            mkdirat(new_fd, subvolume.as_str(), Mode::from_bits_truncate(0o755))?;
            plain_directory = true;
        }
        r => r?,
    }
    let locked = if flags.contains(F::LOCK_BSD) {
        Some(lock_snapshot(new_fd, &subvolume, plain_directory)?)
    } else {
        None
    };

    let mut copy_flags = CopyFlags::MERGE_EMPTY
        | CopyFlags::SAME_MOUNT
        | CopyFlags::HARDLINKS
        | CopyFlags::ALL_XATTRS;
    copy_flags.set(CopyFlags::SIGINT, flags.contains(F::SIGINT));
    copy_flags.set(CopyFlags::SIGTERM, flags.contains(F::SIGTERM));
    let mut options = CopyTreeOptions {
        flags: copy_flags,
        progress_path,
        progress_bytes,
        ..Default::default()
    };
    let mut r = copy_directory_at_full(dir_fdf, from, new_fd, &subvolume, &mut options).map(drop);
    if r.is_ok() && flags.contains(F::READ_ONLY) {
        if !plain_directory {
            r = btrfs_subvol_set_read_only_at(new_fd, &subvolume, true);
        } else if flags.contains(F::FALLBACK_IMMUTABLE) {
            // The closest thing there is. It is not recursive though.
            let _ = chattr_at(new_fd, &subvolume, FS_IMMUTABLE_FL, FS_IMMUTABLE_FL);
        }
    }
    if r.is_err() {
        let _ = rm_rf_at(
            new_fd,
            &subvolume,
            RemoveFlags::ROOT | RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME,
        );
    }
    r.map(|()| locked)
}

fn lock_snapshot(dir_fd: BorrowedFd, name: &str, may_be_directory: bool) -> Result<OwnedFd> {
    let flags = OFlag::O_RDONLY
        | OFlag::O_NOCTTY
        | OFlag::O_CLOEXEC
        | OFlag::O_DIRECTORY
        | OFlag::O_NOFOLLOW;
    let fd = xopenat_lock(dir_fd, name, flags, LockType::Bsd, libc::LOCK_EX)?;
    // Somebody may have replaced it meanwhile.
    if may_be_directory || btrfs_is_subvol_fd(fd.as_fd())? {
        Ok(fd)
    } else {
        Err(Errno::EEXIST)
    }
}

fn subvol_snapshot_children(
    old_fd: BorrowedFd,
    new_fd: BorrowedFd,
    subvolume: &str,
    old_id: Option<u64>,
    flags: BtrfsSnapshotFlags,
) -> Result<Option<OwnedFd>> {
    use BtrfsSnapshotFlags as F;
    #[repr(C)]
    struct Args {
        fd: i64,
        transid: u64,
        flags: u64,
        unused: [u64; 4],
        name: [u8; 4040],
    }
    let read_only = flags.contains(F::READ_ONLY);
    let mut args = Args {
        fd: old_fd.as_raw_fd().into(),
        transid: 0,
        flags: if read_only { BTRFS_SUBVOL_RDONLY } else { 0 },
        unused: [0; 4],
        name: [0; 4040],
    };
    args.name[..subvolume.len()].copy_from_slice(subvolume.as_bytes());
    btrfs_ioctl(new_fd, WRITE, 23, &mut args)?;

    let locked = if flags.contains(F::LOCK_BSD) {
        Some(lock_snapshot(new_fd, subvolume, false)?)
    } else {
        None
    };
    if !flags.intersects(F::RECURSIVE | F::QUOTA) {
        return Ok(locked);
    }
    let old_id = match old_id {
        Some(id) => id,
        None => btrfs_subvol_get_id_fd(old_fd)?,
    };
    let snapshot_fd = open_subdirectory(new_fd, subvolume)?;
    let snapshot_fd = snapshot_fd.as_fd();
    let new_id = btrfs_subvol_get_id_fd(snapshot_fd)?;
    // Failure to set up quota groups is no reason not to use the snapshot.
    if flags.contains(F::QUOTA) {
        let _ = copy_quota_hierarchy(new_fd, old_id, new_id);
    }
    if flags.contains(F::RECURSIVE) {
        for child in child_subvolumes(old_fd)? {
            // The new one may itself be below the old one.
            if child.0 != new_id {
                snapshot_child(old_fd, snapshot_fd, child, flags)?;
            }
        }
    }
    if flags.contains(F::QUOTA) {
        let _ = copy_subtree_quota_limits(new_fd, old_id, new_id);
    }
    Ok(locked)
}

/// In a snapshot there is an empty directory for every subvolume of the original.
fn snapshot_child(
    old_fd: BorrowedFd,
    snapshot_fd: BorrowedFd,
    child: (u64, u64),
    flags: BtrfsSnapshotFlags,
) -> Result {
    use BtrfsSnapshotFlags as F;
    let (path, name) = child_subvolume_path(old_fd, child)?;
    let old_child_fd = open_subdirectory(old_fd, &path_join(&[&path, &name]))?;
    let new_child_fd = open_subdirectory(snapshot_fd, if path.is_empty() { "." } else { &path })?;
    let read_only = flags.contains(F::READ_ONLY);
    if read_only {
        btrfs_subvol_set_read_only_fd(snapshot_fd, false)?;
    }
    let r = unlinkat(&new_child_fd, name.as_str(), UnlinkatFlags::RemoveDir).and_then(|()| {
        let flags = flags - (F::FALLBACK_COPY | F::LOCK_BSD);
        subvol_snapshot_children(
            old_child_fd.as_fd(),
            new_child_fd.as_fd(),
            &name,
            Some(child.0),
            flags,
        )
    });
    let restored = if read_only {
        btrfs_subvol_set_read_only_fd(snapshot_fd, true)
    } else {
        Ok(())
    };
    r.and(restored)
}

const BTRFS_ROOT_TREE_OBJECTID: u64 = 1;
const BTRFS_QUOTA_TREE_OBJECTID: u64 = 8;
const BTRFS_ROOT_BACKREF_KEY: u32 = 144;
const BTRFS_QGROUP_INFO_KEY: u32 = 242;
const BTRFS_QGROUP_LIMIT_KEY: u32 = 244;
const BTRFS_QGROUP_RELATION_KEY: u32 = 246;

/// All items of the type for the object in one of the trees, as offset and content. Needs
/// `CAP_SYS_ADMIN`.
fn tree_search(
    fd: BorrowedFd,
    tree_id: u64,
    objectid: u64,
    kind: u32,
) -> Result<Vec<(u64, Vec<u8>)>> {
    const HEADER: usize = 32;
    #[repr(C)]
    struct Args {
        tree_id: u64,
        min_objectid: u64,
        max_objectid: u64,
        min_offset: u64,
        max_offset: u64,
        min_transid: u64,
        max_transid: u64,
        min_type: u32,
        max_type: u32,
        nr_items: u32,
        unused: [u32; 9],
        buf: [u8; 3992],
    }
    let mut found = Vec::new();
    let mut next = Some(0);
    while let Some(min_offset) = next {
        let mut args = Args {
            tree_id,
            min_objectid: objectid,
            max_objectid: objectid,
            min_offset,
            max_offset: u64::MAX,
            min_transid: 0,
            max_transid: u64::MAX,
            min_type: kind,
            max_type: kind,
            nr_items: 256,
            unused: [0; 9],
            buf: [0; 3992],
        };
        btrfs_ioctl(fd, READ | WRITE, 17, &mut args)?;
        if args.nr_items == 0 {
            break;
        }
        let mut rest = &args.buf[..];
        for _ in 0..args.nr_items {
            // struct btrfs_ioctl_search_header: transid, objectid, offset, type and length
            let (header, after) = rest.split_at_checked(HEADER).ok_or(Errno::EBADMSG)?;
            let long = |i: usize| bytes_at(header, i).map(u64::from_ne_bytes);
            let int = |i: usize| bytes_at(header, i).map(u32::from_ne_bytes);
            let (body, after) = after
                .split_at_checked(int(28)? as usize)
                .ok_or(Errno::EBADMSG)?;
            rest = after;
            let offset = long(16)?;
            if long(8)? == objectid && int(24)? == kind {
                found.push((offset, body.to_vec()));
            }
            next = offset.checked_add(1);
        }
    }
    Ok(found)
}

const BTRFS_CHUNK_TREE_OBJECTID: u64 = 3;
const BTRFS_FIRST_CHUNK_TREE_OBJECTID: u64 = 256;
const BTRFS_EXTENT_DATA_KEY: u32 = 108;
const BTRFS_CHUNK_ITEM_KEY: u32 = 228;
const BTRFS_FILE_EXTENT_REG: u8 = 1;
const BTRFS_FILE_EXTENT_PREALLOC: u8 = 2;
/// All kinds of RAID, and DUP.
const BTRFS_BLOCK_GROUP_PROFILE_MASK: u64 = 0xff << 3;

fn bytes_at<const N: usize>(b: &[u8], i: usize) -> Result<[u8; N]> {
    b.get(i..)
        .and_then(|b| b.first_chunk())
        .copied()
        .ok_or(Errno::EBADMSG)
}

fn le_u64(b: &[u8], i: usize) -> Result<u64> {
    bytes_at(b, i).map(u64::from_le_bytes)
}

/// Maps the start of an extent to an address on the device. The chunks are pairs of a logical address and a
/// `struct btrfs_chunk`, sorted by the address.
fn extent_physical_offset(extent: &[u8], chunks: &[(u64, Vec<u8>)]) -> Result<u64> {
    let refuse = |why: &str| {
        crate::log_debug!("Cannot get physical address for btrfs extent: {why}");
        Err(Errno::EINVAL)
    };
    // struct btrfs_file_extent_item: compression, encryption and other encodings are at 16, the type at 20.
    let kind = *extent.get(20).ok_or(Errno::EBADMSG)?;
    if !matches!(kind, BTRFS_FILE_EXTENT_REG | BTRFS_FILE_EXTENT_PREALLOC) {
        return refuse(&format!("invalid type {kind}"));
    }
    if extent[16..20] != [0; 4] {
        return refuse("has incompatible property");
    }
    let logical = le_u64(extent, 21)?;
    if logical == 0 {
        return refuse("failed to get logical offset");
    }

    let next = chunks.partition_point(|(offset, _)| *offset <= logical);
    let Some((offset, chunk)) = next.checked_sub(1).map(|i| &chunks[i]) else {
        return refuse("no matching chunk found");
    };
    let relative_chunk = logical - offset;
    if relative_chunk >= le_u64(chunk, 0)? {
        return refuse("no matching chunk found");
    }
    if le_u64(chunk, 24)? & BTRFS_BLOCK_GROUP_PROFILE_MASK != 0 {
        return refuse("unsupported profile");
    }
    let stripe_len = le_u64(chunk, 16)?;
    let n_stripes = u64::from(u16::from_le_bytes([chunk[44], chunk[45]]));
    let stripe_nr = relative_chunk / stripe_len;
    // The stripes start at 48 and have 32 bytes, with the offset on the device after its ID.
    let stripe_offset = le_u64(chunk, 48 + 32 * (stripe_nr % n_stripes) as usize + 8)?;
    Ok(stripe_offset + stripe_nr / n_stripes * stripe_len + relative_chunk % stripe_len)
}

/// Where a file starts on its device, for swap files, which are not copied on write. `ENODATA` if it is empty, `EINVAL`
/// if there is no such place. Needs `CAP_SYS_ADMIN`.
pub fn btrfs_get_file_physical_offset_fd(fd: BorrowedFd) -> Result<u64> {
    let st = fstat(fd)?;
    fd_verify_regular(fd)?;
    verify_btrfs(fd)?;
    let flags = read_attr_fd(fd)?;
    if flags & FS_NOCOW_FL == 0 || flags & FS_COMPR_FL != 0 {
        crate::log_debug!("Cannot get physical address for btrfs extent: CoW enabled");
        return Err(Errno::EINVAL);
    }
    let subvol_id = btrfs_subvol_get_id_fd(fd)?;

    let chunks = tree_search(
        fd,
        BTRFS_CHUNK_TREE_OBJECTID,
        BTRFS_FIRST_CHUNK_TREE_OBJECTID,
        BTRFS_CHUNK_ITEM_KEY,
    )?;
    for (_, chunk) in &chunks {
        let n_stripes = chunk
            .get(44..46)
            .map_or(0, |b| usize::from(u16::from_le_bytes([b[0], b[1]])));
        if n_stripes == 0 || le_u64(chunk, 16)? == 0 || chunk.len() < 48 + 32 * n_stripes {
            return Err(Errno::EBADMSG);
        }
    }
    let extents = tree_search(fd, subvol_id, st.st_ino, BTRFS_EXTENT_DATA_KEY)?;
    let (_, extent) = extents.first().ok_or(Errno::ENODATA)?;
    extent_physical_offset(extent, &chunks)
}

/// Without quotas there is no such tree.
fn quota_search(fd: BorrowedFd, objectid: u64, kind: u32) -> Result<Vec<(u64, Vec<u8>)>> {
    verify_btrfs(fd)?;
    match tree_search(fd, BTRFS_QUOTA_TREE_OBJECTID, objectid, kind) {
        Err(Errno::ENOENT) => Ok(Vec::new()),
        r => r,
    }
}

/// The subvolume this one is in, `None` for the topmost one.
pub fn btrfs_subvol_get_parent(fd: BorrowedFd, subvol_id: u64) -> Result<Option<u64>> {
    verify_btrfs(fd)?;
    let l = tree_search(
        fd,
        BTRFS_ROOT_TREE_OBJECTID,
        subvol_id,
        BTRFS_ROOT_BACKREF_KEY,
    )?;
    Ok(l.first().map(|(offset, _)| *offset))
}

const BTRFS_QGROUP_LIMIT_MAX_RFER: u64 = 1 << 0;
const BTRFS_QGROUP_LIMIT_MAX_EXCL: u64 = 1 << 1;
const BTRFS_QGROUP_LEVEL_SHIFT: u32 = 48;

pub fn btrfs_qgroupid_make(level: u64, id: u64) -> Result<u64> {
    if level >= 1 << (64 - BTRFS_QGROUP_LEVEL_SHIFT) || id >= 1 << BTRFS_QGROUP_LEVEL_SHIFT {
        return Err(Errno::EINVAL);
    }
    Ok(level << BTRFS_QGROUP_LEVEL_SHIFT | id)
}

/// Level and ID. The groups of subvolumes are on level 0, with their ID.
pub fn btrfs_qgroupid_split(qgroupid: u64) -> (u64, u64) {
    (
        qgroupid >> BTRFS_QGROUP_LEVEL_SHIFT,
        qgroupid & ((1 << BTRFS_QGROUP_LEVEL_SHIFT) - 1),
    )
}

/// Waits up to ten times for a scan to end that keeps the quota groups busy.
fn unless_scanning<T>(fd: BorrowedFd, nr: u32, dir: u32, args: &mut T) -> Result<i32> {
    for _ in 0..10 {
        match btrfs_ioctl(fd, dir, nr, args) {
            Err(Errno::EBUSY) => {}
            r => return r,
        }
        // SAFETY: BTRFS_IOC_QUOTA_RESCAN_WAIT takes nothing.
        unsafe { libc::ioctl(fd.as_raw_fd(), 0x942e) };
    }
    btrfs_ioctl(fd, dir, nr, args)
}

fn qgroup_create_or_destroy(fd: BorrowedFd, create: bool, qgroupid: u64) -> Result {
    verify_btrfs(fd)?;
    match unless_scanning(fd, 42, WRITE, &mut [u64::from(create), qgroupid]) {
        // What older kernels say if quotas are not enabled.
        Err(Errno::EINVAL) => Err(Errno::ENOTCONN),
        r => r.map(drop),
    }
}

/// `ENOTCONN` if quotas are not enabled.
pub fn btrfs_qgroup_create(fd: BorrowedFd, qgroupid: u64) -> Result {
    qgroup_create_or_destroy(fd, true, qgroupid)
}

pub fn btrfs_qgroup_destroy(fd: BorrowedFd, qgroupid: u64) -> Result {
    qgroup_create_or_destroy(fd, false, qgroupid)
}

fn qgroup_assign_or_unassign(fd: BorrowedFd, assign: bool, child: u64, parent: u64) -> Result {
    verify_btrfs(fd)?;
    if unless_scanning(fd, 41, WRITE, &mut [u64::from(assign), child, parent])? > 0 {
        // The numbers are no longer right. This starts a scan.
        let _ = btrfs_ioctl(fd, WRITE, 44, &mut [0u64; 8]);
    }
    Ok(())
}

pub fn btrfs_qgroup_assign(fd: BorrowedFd, child: u64, parent: u64) -> Result {
    qgroup_assign_or_unassign(fd, true, child, parent)
}

pub fn btrfs_qgroup_unassign(fd: BorrowedFd, child: u64, parent: u64) -> Result {
    qgroup_assign_or_unassign(fd, false, child, parent)
}

pub fn btrfs_qgroup_find_parents(fd: BorrowedFd, qgroupid: u64) -> Result<Vec<u64>> {
    // Relations are there in both directions, and the parent has the higher level.
    let l = quota_search(fd, qgroupid, BTRFS_QGROUP_RELATION_KEY)?;
    Ok(l.into_iter()
        .map(|(offset, _)| offset)
        .filter(|offset| *offset >= qgroupid)
        .collect())
}

/// Along with the groups it is in that have the same ID on a higher level.
pub fn btrfs_qgroup_destroy_recursive(fd: BorrowedFd, qgroupid: u64) -> Result {
    let (_, id) = btrfs_qgroupid_split(qgroupid);
    for parent in btrfs_qgroup_find_parents(fd, qgroupid)? {
        btrfs_qgroup_unassign(fd, qgroupid, parent)?;
        if btrfs_qgroupid_split(parent).1 == id {
            let _ = btrfs_qgroup_destroy_recursive(fd, parent);
        }
    }
    btrfs_qgroup_destroy(fd, qgroupid)
}

/// The lowest group above a subvolume that has the same ID, which is for everything below it. Only
/// there after [`btrfs_subvol_auto_qgroup_fd`] or something equivalent.
pub fn btrfs_subvol_find_subtree_qgroup(fd: BorrowedFd, subvol_id: u64) -> Result<Option<u64>> {
    if btrfs_qgroupid_split(subvol_id).0 != 0 {
        return Err(Errno::EINVAL);
    }
    let parents = btrfs_qgroup_find_parents(fd, subvol_id)?;
    Ok(parents
        .into_iter()
        .filter(|p| btrfs_qgroupid_split(*p).1 == subvol_id)
        .min())
}

/// Returns whether there were any limits.
pub fn btrfs_qgroup_copy_limits(
    fd: BorrowedFd,
    old_qgroupid: u64,
    new_qgroupid: u64,
) -> Result<bool> {
    // MAX_RFER, MAX_EXCL, RSV_RFER and RSV_EXCL
    const FLAGS: u64 = 0xf;
    let l = quota_search(fd, 0, BTRFS_QGROUP_LIMIT_KEY)?;
    let Some((_, limits)) = l.iter().find(|(offset, _)| *offset == old_qgroupid) else {
        return Ok(false);
    };
    // struct btrfs_qgroup_limit_item, whose members are those of struct btrfs_qgroup_limit
    let mut args = [new_qgroupid, 0, 0, 0, 0, 0];
    for (i, arg) in args[1..].iter_mut().enumerate() {
        *arg = le_u64(limits, i * 8)?;
    }
    args[1] &= FLAGS;
    unless_scanning(fd, 43, READ, &mut args)?;
    Ok(true)
}

/// Puts a subvolume into the same quota groups as its parent, unless it is in one already. Returns
/// whether that changed anything.
///
/// With an intermediary group it gets one of its own in between, with its ID and one level below the
/// lowest group of the parent, or on level 255 if there is none. Subvolumes created below it later
/// are to be put there. If this is done for every subvolume, each is accounted with its parents.
pub fn btrfs_subvol_auto_qgroup_fd(
    fd: BorrowedFd,
    subvol_id: u64,
    intermediary: bool,
) -> Result<bool> {
    let real_fd = fd_reopen_condition(fd, OFlag::O_RDONLY | OFlag::O_CLOEXEC, OFlag::O_PATH)?;
    let fd = real_fd.as_ref().map_or(fd, AsFd::as_fd);
    let subvol_id = if subvol_id != 0 {
        subvol_id
    } else if btrfs_is_subvol_fd(fd)? {
        btrfs_subvol_get_id_fd(fd)?
    } else {
        return Err(Errno::ENOTTY);
    };
    if !btrfs_qgroup_find_parents(fd, subvol_id)?.is_empty() {
        return Ok(false);
    }
    let parents = match btrfs_subvol_get_parent(fd, subvol_id)? {
        Some(parent) => btrfs_qgroup_find_parents(fd, parent)?,
        None => Vec::new(),
    };
    let unless_there = |r: Result| match r {
        Err(Errno::EEXIST) => Ok(false),
        r => r.map(|()| true),
    };
    let mut changed = false;
    if !intermediary {
        for parent in parents {
            changed |= unless_there(btrfs_qgroup_assign(fd, subvol_id, parent))?;
        }
        return Ok(changed);
    }

    let lowest = parents
        .iter()
        .map(|p| btrfs_qgroupid_split(*p).0)
        .min()
        .unwrap_or(256)
        .min(256);
    if lowest <= 1 {
        return Err(Errno::EBUSY);
    }
    let qgroupid = btrfs_qgroupid_make(lowest - 1, subvol_id)?;
    let created = unless_there(btrfs_qgroup_create(fd, qgroupid))?;
    changed |= created;
    let assignments = parents
        .iter()
        .map(|p| (qgroupid, *p))
        .chain([(subvol_id, qgroupid)]);
    for (child, parent) in assignments {
        match unless_there(btrfs_qgroup_assign(fd, child, parent)) {
            Ok(c) => changed |= c,
            Err(e) => {
                if created {
                    let _ = btrfs_qgroup_destroy_recursive(fd, qgroupid);
                }
                return Err(e);
            }
        }
    }
    Ok(changed)
}

/// Only what [`btrfs_subvol_auto_qgroup_fd`] can set up.
fn copy_quota_hierarchy(fd: BorrowedFd, old_id: u64, new_id: u64) -> Result {
    let old_qgroups = btrfs_qgroup_find_parents(fd, old_id)?;
    if old_qgroups.is_empty() {
        return Ok(());
    }
    let parent_qgroups = match btrfs_subvol_get_parent(fd, old_id)? {
        Some(parent) => btrfs_qgroup_find_parents(fd, parent)?,
        None => Vec::new(),
    };
    let intermediary = old_qgroups
        .iter()
        .any(|q| btrfs_qgroupid_split(*q).1 == old_id);
    if intermediary || old_qgroups.iter().any(|q| parent_qgroups.contains(q)) {
        btrfs_subvol_auto_qgroup_fd(fd, new_id, intermediary)?;
    }
    Ok(())
}

fn copy_subtree_quota_limits(fd: BorrowedFd, old_id: u64, new_id: u64) -> Result {
    btrfs_qgroup_copy_limits(fd, old_id, new_id)?;
    if let Some(old) = btrfs_subvol_find_subtree_qgroup(fd, old_id)?
        && let Some(new) = btrfs_subvol_find_subtree_qgroup(fd, new_id)?
    {
        btrfs_qgroup_copy_limits(fd, old, new)?;
    }
    Ok(())
}

/// `u64::MAX` for no limit, or if it is not known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BtrfsQuotaInfo {
    pub referenced: u64,
    pub exclusive: u64,
    pub referenced_max: u64,
    pub exclusive_max: u64,
}

/// The group of the subvolume `fd` is on if `qgroupid` is 0.
fn qgroupid_or_own(fd: BorrowedFd, qgroupid: u64) -> Result<u64> {
    if qgroupid == 0 {
        return btrfs_subvol_get_id_fd(fd);
    }
    verify_btrfs(fd)?;
    Ok(qgroupid)
}

/// `ENODATA` if there is no such group.
pub fn btrfs_qgroup_get_quota_fd(fd: BorrowedFd, qgroupid: u64) -> Result<BtrfsQuotaInfo> {
    let qgroupid = qgroupid_or_own(fd, qgroupid)?;
    let item = |kind| -> Result<Option<Vec<u64>>> {
        let l = quota_search(fd, 0, kind)?;
        let body = l.into_iter().find(|(offset, _)| *offset == qgroupid);
        Ok(body.map(|(_, b)| {
            let (longs, _) = b.as_chunks();
            longs.iter().copied().map(u64::from_le_bytes).collect()
        }))
    };
    // struct btrfs_qgroup_info_item: generation, rfer, rfer_cmpr, excl, excl_cmpr
    let info = item(BTRFS_QGROUP_INFO_KEY)?;
    // struct btrfs_qgroup_limit_item: flags, max_rfer, max_excl, rsv_rfer, rsv_excl
    let limit = item(BTRFS_QGROUP_LIMIT_KEY)?;
    if info.is_none() && limit.is_none() {
        return Err(Errno::ENODATA);
    }
    let usage = |i: usize| {
        info.as_ref()
            .and_then(|l| l.get(i))
            .copied()
            .unwrap_or(u64::MAX)
    };
    let max = |flag: u64, i: usize| {
        let l = limit
            .as_ref()
            .filter(|l| l.first().is_some_and(|flags| flags & flag != 0));
        l.and_then(|l| l.get(i)).copied().unwrap_or(u64::MAX)
    };
    Ok(BtrfsQuotaInfo {
        referenced: usage(1),
        exclusive: usage(3),
        referenced_max: max(BTRFS_QGROUP_LIMIT_MAX_RFER, 1),
        exclusive_max: max(BTRFS_QGROUP_LIMIT_MAX_EXCL, 2),
    })
}

/// The group for everything below a subvolume, or that of the subvolume alone if there is none.
fn subtree_or_leaf_qgroup(fd: BorrowedFd, subvol_id: u64) -> Result<u64> {
    let subvol_id = if subvol_id == 0 {
        btrfs_subvol_get_id_fd(fd)?
    } else {
        subvol_id
    };
    Ok(btrfs_subvol_find_subtree_qgroup(fd, subvol_id)?.unwrap_or(subvol_id))
}

/// Usage and limits of everything below a subvolume, or of that subvolume alone unless
/// [`btrfs_subvol_auto_qgroup_fd`] was used. 0 is the subvolume that `fd` is on.
pub fn btrfs_subvol_get_subtree_quota_fd(fd: BorrowedFd, subvol_id: u64) -> Result<BtrfsQuotaInfo> {
    btrfs_qgroup_get_quota_fd(fd, subtree_or_leaf_qgroup(fd, subvol_id)?)
}

/// `u64::MAX` for no limit.
pub fn btrfs_qgroup_set_limit_fd(fd: BorrowedFd, qgroupid: u64, referenced_max: u64) -> Result {
    let qgroupid = qgroupid_or_own(fd, qgroupid)?;
    // struct btrfs_ioctl_qgroup_limit_args: qgroupid, flags, max_rfer, max_excl, rsv_rfer, rsv_excl
    let mut args = [
        qgroupid,
        BTRFS_QGROUP_LIMIT_MAX_RFER,
        referenced_max,
        0,
        0,
        0,
    ];
    unless_scanning(fd, 43, READ, &mut args).map(drop)
}

pub fn btrfs_qgroup_set_limit(path: &str, qgroupid: u64, referenced_max: u64) -> Result {
    btrfs_qgroup_set_limit_fd(open_directory(path)?.as_fd(), qgroupid, referenced_max)
}

pub fn btrfs_subvol_set_subtree_quota_limit_fd(
    fd: BorrowedFd,
    subvol_id: u64,
    referenced_max: u64,
) -> Result {
    btrfs_qgroup_set_limit_fd(fd, subtree_or_leaf_qgroup(fd, subvol_id)?, referenced_max)
}

pub fn btrfs_subvol_set_subtree_quota_limit(
    path: &str,
    subvol_id: u64,
    referenced_max: u64,
) -> Result {
    btrfs_subvol_set_subtree_quota_limit_fd(
        open_directory(path)?.as_fd(),
        subvol_id,
        referenced_max,
    )
}

pub fn btrfs_subvol_auto_qgroup(path: &str, subvol_id: u64, intermediary: bool) -> Result<bool> {
    btrfs_subvol_auto_qgroup_fd(open_directory(path)?.as_fd(), subvol_id, intermediary)
}

pub fn btrfs_quota_enable_fd(fd: BorrowedFd, enable: bool) -> Result {
    verify_btrfs(fd)?;
    // struct btrfs_ioctl_quota_ctl_args: BTRFS_QUOTA_CTL_ENABLE or _DISABLE, status
    btrfs_ioctl(
        fd,
        READ | WRITE,
        40,
        &mut [if enable { 1u64 } else { 2 }, 0],
    )
    .map(drop)
}

pub fn btrfs_quota_enable(path: &str, enable: bool) -> Result {
    btrfs_quota_enable_fd(open_directory(path)?.as_fd(), enable)
}

/// While this is true the numbers are not to be relied on.
pub fn btrfs_quota_scan_ongoing(fd: BorrowedFd) -> Result<bool> {
    let mut args = [0u64; 8];
    btrfs_ioctl(fd, READ, 45, &mut args)?;
    Ok(args[0] != 0)
}

fn open_directory(path: &str) -> Result<OwnedFd> {
    let flags = OFlag::O_RDONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    nix::fcntl::open(path, flags, Mode::empty())
}

#[derive(Clone, Copy, Debug)]
pub struct BtrfsSubvolInfo {
    pub subvol_id: u64,
    /// Creation time
    pub otime: Usec,
    /// Change time
    pub ctime: Usec,
    pub uuid: Id128,
    /// Of the subvolume that this is a snapshot of.
    pub parent_uuid: Id128,
    pub read_only: bool,
}

/// Of the subvolume that `fd` is on.
pub fn btrfs_subvol_get_info_fd(fd: BorrowedFd) -> Result<BtrfsSubvolInfo> {
    #[repr(C)]
    struct Args {
        treeid: u64,
        name: [u8; 256],
        parent_id: u64,
        dirid: u64,
        generation: u64,
        flags: u64,
        uuid: [u8; 16],
        parent_uuid: [u8; 16],
        received_uuid: [u8; 16],
        /// For ctime, otime, stime and rtime.
        transid: [u64; 4],
        /// Seconds, and nanoseconds in the first half of the second number in memory.
        time: [(u64, u32, u32); 4],
        reserved: [u64; 8],
    }
    let flags = OFlag::O_CLOEXEC | OFlag::O_RDONLY | OFlag::O_DIRECTORY;
    let real_fd = fd_reopen_condition(fd, flags, OFlag::O_PATH)?;
    let fd = real_fd.as_ref().map_or(fd, AsFd::as_fd);
    verify_btrfs(fd)?;
    // SAFETY: plain numbers.
    let mut args: Args = unsafe { std::mem::zeroed() };
    btrfs_ioctl(fd, READ, 60, &mut args)?;
    let usec = |(sec, nsec, _): (u64, u32, u32)| sec * USEC_PER_SEC + Usec::from(nsec) / 1000;
    Ok(BtrfsSubvolInfo {
        subvol_id: args.treeid,
        ctime: usec(args.time[0]),
        otime: usec(args.time[1]),
        uuid: Id128::from_bytes(args.uuid),
        parent_uuid: Id128::from_bytes(args.parent_uuid),
        read_only: args.flags & BTRFS_ROOT_SUBVOL_RDONLY != 0,
    })
}

pub fn btrfs_defrag_fd(fd: BorrowedFd) -> Result {
    fd_verify_regular(fd)?;
    let request = WRITE << 30 | (size_of::<BtrfsIoctlVolArgs>() as u32) << 16 | 0x94 << 8 | 2;
    // SAFETY: the kernel does not look at the argument.
    Errno::result(unsafe {
        libc::ioctl(
            fd.as_raw_fd(),
            request as _,
            std::ptr::null_mut::<libc::c_void>(),
        )
    })
    .map(drop)
}

pub fn btrfs_defrag(path: &str) -> Result {
    let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NOFOLLOW;
    btrfs_defrag_fd(nix::fcntl::open(path, flags, Mode::empty())?.as_fd())
}

/// `struct btrfs_ioctl_dev_replace_args` with the parameters of the start command.
#[repr(C)]
struct BtrfsIoctlDevReplaceArgs {
    cmd: u64,
    result: u64,
    srcdevid: u64,
    cont_reading_from_srcdev_mode: u64,
    srcdev_name: [u8; 1025],
    tgtdev_name: [u8; 1025],
    spare: [u64; 64],
}

const _: () = assert!(
    size_of::<BtrfsIoctlDevReplaceArgs>() == 2600,
    "the ioctl number has the size in it"
);

/// Moves what is on a device of the file system to `target`, which becomes a device of it instead. Returns when that is
/// finished.
pub fn btrfs_replace(mountpoint: BorrowedFd, device_id: u64, target: &str) -> Result {
    const BTRFS_IOCTL_DEV_REPLACE_CMD_START: u64 = 0;

    let mut replace = BtrfsIoctlDevReplaceArgs {
        cmd: BTRFS_IOCTL_DEV_REPLACE_CMD_START,
        result: u64::MAX,
        srcdevid: device_id,
        cont_reading_from_srcdev_mode: 0,
        srcdev_name: [0; 1025],
        tgtdev_name: [0; 1025],
        spare: [0; 64],
    };
    if target.len() >= replace.tgtdev_name.len() {
        crate::log_debug!("Path to the btrfs replace target is too long");
        return Err(Errno::EINVAL);
    }
    replace.tgtdev_name[..target.len()].copy_from_slice(target.as_bytes());

    btrfs_ioctl(mountpoint, WRITE | READ, 53, &mut replace)?;

    let (errno, message) = match replace.result {
        0 => return Ok(()),
        1 => (Errno::ECANCELED, "btrfs replace was not started"),
        2 => (
            Errno::EALREADY,
            "btrfs replace was already started on this device",
        ),
        3 => (Errno::EBUSY, "btrfs scrub is in progress"),
        _ => (Errno::EIO, "An unknown btrfs error status occurred"),
    };
    crate::log_debug!("{message}");
    Err(errno)
}

/// Grows the file system to the size of one of its devices.
pub fn btrfs_resize_max(mountpoint: BorrowedFd, devid: u64) -> Result {
    let mut args = BtrfsIoctlVolArgs::new(0, &format!("{devid}:max"));
    btrfs_ioctl(mountpoint, WRITE, 3, &mut args).map(drop)
}

/// What gets mounted if no subvolume is given.
pub fn btrfs_subvol_make_default(path: &str) -> Result {
    let flags = OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let fd = nix::fcntl::open(path, flags, Mode::empty())?;
    let mut id = btrfs_subvol_get_id_fd(fd.as_fd())?;
    btrfs_ioctl(fd.as_fd(), WRITE, 19, &mut id).map(drop)
}

#[cfg(test)]
#[path = "tests/btrfs_util.rs"]
mod tests;
