//! `src/shared/shift-uid.c`: moving a whole directory tree to another range of 65536 users.

use std::ffi::CStr;
use std::os::fd::{AsFd, BorrowedFd};

use nix::fcntl::{AT_FDCWD, AtFlags, OFlag, openat};
use nix::sys::stat::{FchmodatFlags, FileStat, Mode, fchmod, fchmodat, fstat, fstatat};
use nix::sys::statvfs::{FsFlags, fstatvfs};
use nix::unistd::{Gid, Uid, fchown, fchownat};

use crate::acl_util::{Acl, AclTag, AclType, inode_type_can_acl};
use crate::fd_util::fd_get_path;
use crate::filesystems::*;
use crate::fs_util::access_fd;
use crate::stat_util::{is_fs_type, xstatfsat};
use crate::user_util::{gid_is_valid, uid_is_valid};
use crate::{Errno, Result};

/// The users of the topmost directory while the tree is being changed. No container gets this range,
/// so it tells that the work was interrupted.
const UID_BUSY_BASE: u32 = 0xfffe_0000;
const UID_BUSY_MASK: u32 = 0xffff_0000;

/// `None` if nothing changes.
fn shift_acl(mut acl: Acl, shift: u32) -> Result<Option<Acl>> {
    let mut modify = false;
    for e in acl
        .entries
        .iter_mut()
        .filter(|e| matches!(e.tag, AclTag::User | AclTag::Group))
    {
        let new = shift | (e.id & 0xffff);
        if !uid_is_valid(new) {
            return Err(Errno::EINVAL);
        }
        modify |= new != e.id;
        e.id = new;
    }
    Ok(modify.then_some(acl))
}

fn patch_acls(fd: BorrowedFd<'_>, name: Option<&CStr>, st: &FileStat, shift: u32) -> Result<bool> {
    // Symlinks do not have any.
    if !inode_type_can_acl(st.st_mode) {
        return Ok(false);
    }

    let child = name
        .map(|name| {
            openat(
                fd,
                name,
                OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
                Mode::empty(),
            )
        })
        .transpose()?;
    let fd = child.as_ref().map_or(fd, |c| c.as_fd());

    let mut changed = false;
    let access = match Acl::get_at(fd, AclType::Access) {
        Err(Errno::EOPNOTSUPP) => return Ok(false),
        r => r?,
    };
    if let Some(shifted) = shift_acl(access, shift)? {
        shifted.set_at(fd, AclType::Access)?;
        changed = true;
    }
    if st.st_mode & libc::S_IFMT == libc::S_IFDIR
        && let Some(shifted) = shift_acl(Acl::get_at(fd, AclType::Default)?, shift)?
    {
        shifted.set_at(fd, AclType::Default)?;
        changed = true;
    }
    Ok(changed)
}

/// Of the file `name` in the directory `fd`, or `fd` itself.
fn patch_fd(fd: BorrowedFd<'_>, name: Option<&CStr>, st: &FileStat, shift: u32) -> Result<bool> {
    let new_uid = shift | (st.st_uid & 0xffff);
    let new_gid = shift | (st.st_gid & 0xffff);
    if !uid_is_valid(new_uid) || !gid_is_valid(new_gid) {
        return Err(Errno::EINVAL);
    }

    let mut changed = false;
    if st.st_uid != new_uid || st.st_gid != new_gid {
        let (uid, gid) = (Some(Uid::from_raw(new_uid)), Some(Gid::from_raw(new_gid)));
        let mode = Mode::from_bits_truncate(st.st_mode);
        // chown() sometimes changes the mode, so that is restored. Symlinks have none.
        match name {
            Some(name) => {
                fchownat(fd, name, uid, gid, AtFlags::AT_SYMLINK_NOFOLLOW)?;
                if st.st_mode & libc::S_IFMT != libc::S_IFLNK {
                    fchmodat(fd, name, mode, FchmodatFlags::FollowSymlink)?;
                }
            }
            None => {
                fchown(fd, uid, gid)?;
                fchmod(fd, mode)?;
            }
        }
        changed = true;
    }

    Ok(patch_acls(fd, name, st, shift)? || changed)
}

/// Those where the owner is up to the kernel, or refers to resources of the host.
const FULLY_USERNS_COMPATIBLE: [FsType; 16] = [
    BINFMTFS_MAGIC,
    CGROUP_SUPER_MAGIC,
    CGROUP2_SUPER_MAGIC,
    DEBUGFS_MAGIC,
    DEVPTS_SUPER_MAGIC,
    EFIVARFS_MAGIC,
    HUGETLBFS_MAGIC,
    MQUEUE_MAGIC,
    PROC_SUPER_MAGIC,
    PSTOREFS_MAGIC,
    SELINUX_MAGIC,
    SMACK_MAGIC,
    SECURITYFS_MAGIC,
    BPF_FS_MAGIC,
    TRACEFS_MAGIC,
    SYSFS_MAGIC,
];

const OPEN_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_NONBLOCK)
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_CLOEXEC)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_NOATIME);

fn recurse_fd(fd: BorrowedFd<'_>, st: &FileStat, shift: u32, is_toplevel: bool) -> Result<bool> {
    let sfs = xstatfsat(fd, "")?;
    // Mounts are crossed, but there is nothing to do for the likes of /proc and /sys.
    if FULLY_USERNS_COMPATIBLE
        .iter()
        .any(|magic| is_fs_type(&sfs, *magic))
    {
        return Ok(false);
    }

    let skip = |changed| {
        if !is_toplevel {
            let name = fd_get_path(fd).unwrap_or_else(|_| "n/a".to_string());
            log_debug!("Skipping read-only file or directory {name}.");
        }
        Ok(changed)
    };
    let read_only = fstatvfs(fd)?.flags().contains(FsFlags::ST_RDONLY);
    if read_only || access_fd(fd, libc::W_OK) == Err(Errno::EROFS) {
        return skip(false);
    }

    let mut changed = false;
    if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
        let mut names = Vec::new();
        let copy = fd
            .try_clone_to_owned()
            .map_err(|e| crate::errno::errno_of(&e))?;
        for de in nix::dir::Dir::from_fd(copy)?.iter() {
            let name = de?.file_name().to_owned();
            if name != *c"." && name != *c".." {
                names.push(name);
            }
        }
        for name in names {
            let fst = fstatat(fd, name.as_c_str(), AtFlags::AT_SYMLINK_NOFOLLOW)?;
            if fst.st_mode & libc::S_IFMT == libc::S_IFDIR {
                let subdir = openat(fd, name.as_c_str(), OPEN_FLAGS, Mode::empty())?;
                changed |= recurse_fd(subdir.as_fd(), &fst, shift, false)?;
            } else {
                changed |= patch_fd(fd, Some(&name), &fst, shift)?;
            }
        }
    }

    // The directory itself comes last, so that the topmost one tells whether everything is done.
    match patch_fd(fd, None, st, shift) {
        Err(Errno::EROFS) if !is_toplevel => skip(changed),
        r => Ok(r? || changed),
    }
}

/// Changes the upper 16 bits of all users and groups to those of `shift`, and says whether there was
/// anything to do. Whether there is, only the topmost directory decides. `EOPNOTSUPP` unless `shift` is
/// a multiple of 65536 and `range` is 65536.
pub fn path_patch_uid(path: &str, shift: libc::uid_t, range: libc::uid_t) -> Result<bool> {
    let fd = openat(AT_FDCWD, path, OPEN_FLAGS, Mode::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to open '{path}'"))?;

    if shift & 0xffff != 0 {
        log_debug!("UID shift 0x{shift:x} is not at a 2^16 boundary.");
        return Err(Errno::EOPNOTSUPP);
    }
    if shift == UID_BUSY_BASE {
        log_debug!("UID shift 0x{shift:x} conflicts with busy base.");
        return Err(Errno::EINVAL);
    }
    if range != 0x10000 {
        log_debug!("UID range 0x{range:x} is not supported, must be 0x10000.");
        return Err(Errno::EOPNOTSUPP);
    }

    let st = fstat(&fd).map_err(|e| log_debug_errno!(e, "Failed to stat '{path}'"))?;
    if st.st_uid >> 16 != st.st_gid >> 16 {
        log_debug!(
            "UID container ID 0x{:x} does not match GID container ID 0x{:x}.",
            st.st_uid >> 16,
            st.st_gid >> 16
        );
        return Err(Errno::EBADE);
    }
    if (st.st_uid ^ shift) >> 16 == 0 {
        return Ok(false);
    }

    if st.st_uid & UID_BUSY_MASK != UID_BUSY_BASE {
        let busy = |id: u32| UID_BUSY_BASE | (id & !UID_BUSY_MASK);
        let (uid, gid) = (
            Uid::from_raw(busy(st.st_uid)),
            Gid::from_raw(busy(st.st_gid)),
        );
        if let Err(e) = fchown(&fd, Some(uid), Some(gid)) {
            log_debug_errno!(e, "Failed to mark '{path}' as busy, ignoring");
        }
    }

    recurse_fd(fd.as_fd(), &st, shift, true)
        .map_err(|e| log_debug_errno!(e, "Failed to recursively patch UID/GID of '{path}'"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acl_util::{AclEntry, AclPerm};

    #[test]
    fn only_named_users_of_acls_are_shifted() {
        let entry = |tag, id| AclEntry {
            tag,
            perm: AclPerm::empty(),
            id,
        };
        let mut acl = Acl::from_mode(0o644);
        assert_eq!(shift_acl(acl.clone(), 0x20000), Ok(None));
        acl.entries
            .extend([entry(AclTag::User, 0x1_0003), entry(AclTag::Group, 7)]);
        let shifted = shift_acl(acl.clone(), 0x20000).unwrap().unwrap();
        assert_eq!(shifted.entries[..3], acl.entries[..3]);
        assert_eq!(
            shifted.entries[3..],
            [
                entry(AclTag::User, 0x2_0003),
                entry(AclTag::Group, 0x2_0007)
            ]
        );
        assert_eq!(shift_acl(shifted, 0x20000), Ok(None));
    }

    #[test]
    fn unsupported_ranges_are_refused() {
        // Only the owner may open with O_NOATIME.
        let d = crate::tmpfile_util::mkdtemp_malloc(None).unwrap();
        assert_eq!(path_patch_uid(&d, 0x10001, 0x10000), Err(Errno::EOPNOTSUPP));
        assert_eq!(path_patch_uid(&d, 0x10000, 0x20000), Err(Errno::EOPNOTSUPP));
        assert_eq!(
            path_patch_uid(&d, UID_BUSY_BASE, 0x10000),
            Err(Errno::EINVAL)
        );
        std::fs::remove_dir(d).unwrap();
        assert_eq!(
            path_patch_uid("/no/such/directory", 0x10000, 0x10000),
            Err(Errno::ENOENT)
        );
    }
}
