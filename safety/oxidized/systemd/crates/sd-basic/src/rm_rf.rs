use crate::btrfs_util::{BtrfsRemoveFlags, btrfs_might_be_subvol, btrfs_subvol_remove_at};
use crate::dirent_util::{Dirent, read_entries_all};
use crate::fd_util::{AT_FDCWD, fd_get_path, fd_reopen};
use crate::filesystems::CGROUP2_SUPER_MAGIC;
use crate::fs_util::fchmod_opath;
use crate::log::{LOG_DEBUG, LOG_ERR};
use crate::mountpoint_util::is_mount_point_at;
use crate::path_util::filename_is_valid;
use crate::stat_util::{
    is_fs_type, is_temporary_fs, path_is_root_at, stat_verify_directory, xstatfsat,
};
use crate::string_util::strna;
use crate::{Errno, Result};
use nix::NixPath;
use nix::dir::Dir;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{FileStat, Mode, fchmod, fstat, fstatat};
use nix::unistd::{UnlinkatFlags, unlinkat};
use std::ffi::{CStr, CString};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct RemoveFlags: u32 {
        /// Only empty directories, no files.
        const ONLY_DIRECTORIES = 1 << 0;
        /// The directory itself too, not just what is in it.
        const ROOT = 1 << 1;
        /// Without this anything not on a tmpfs is refused with `EPERM`.
        const PHYSICAL = 1 << 2;
        const SUBVOLUME = 1 << 3;
        const MISSING_OK = 1 << 4;
        /// Add permissions to our own directories where they are missing.
        const CHMOD = 1 << 5;
        const CHMOD_RESTORE = 1 << 6;
        const SYNCFS = 1 << 7;
    }
}

fn is_physical_fs(sfs: &libc::statfs) -> bool {
    !is_temporary_fs(sfs) && !is_fs_type(sfs, CGROUP2_SUPER_MAGIC)
}

fn mode(m: libc::mode_t) -> Mode {
    Mode::from_bits_truncate(m & 0o7777)
}

/// Gives ourselves all rights to the directory. Returns the old mode, and whether it changed.
fn patch_dirfd_mode(dfd: BorrowedFd, refuse_already_set: bool) -> Result<(libc::mode_t, bool)> {
    let st = fstat(dfd)?;
    stat_verify_directory(&st)?;
    if st.st_mode & 0o700 == 0o700 {
        return if refuse_already_set {
            Err(Errno::EACCES)
        } else {
            Ok((st.st_mode, false))
        };
    }
    if st.st_uid != nix::unistd::geteuid().as_raw() {
        return Err(Errno::EACCES);
    }
    fchmod_opath(dfd, (st.st_mode | 0o700) & 0o7777)?;
    Ok((st.st_mode, true))
}

/// Tries again with more rights to the directory if they were lacking and `CHMOD` allows it. The
/// directory keeps them, for other entries, unless `CHMOD_RESTORE` is given.
fn harder<T>(dfd: BorrowedFd, flags: RemoveFlags, mut op: impl FnMut() -> Result<T>) -> Result<T> {
    match op() {
        Err(Errno::EACCES) if flags.contains(RemoveFlags::CHMOD) => {}
        r => return r,
    }
    let (old_mode, _) = patch_dirfd_mode(dfd, true)?;
    let r = op();
    if r.is_err() {
        let _ = fchmod(dfd, mode(old_mode));
    } else if flags.contains(RemoveFlags::CHMOD_RESTORE) {
        fchmod(dfd, mode(old_mode))?;
    }
    r
}

pub fn unlinkat_harder<P: ?Sized + NixPath>(
    dfd: BorrowedFd,
    name: &P,
    unlink_flags: UnlinkatFlags,
    flags: RemoveFlags,
) -> Result {
    harder(dfd, flags, || unlinkat(dfd, name, unlink_flags))
}

pub fn fstatat_harder<P: ?Sized + NixPath>(
    dfd: BorrowedFd,
    name: &P,
    at_flags: AtFlags,
    flags: RemoveFlags,
) -> Result<FileStat> {
    harder(dfd, flags, || fstatat(dfd, name, at_flags))
}

/// Opens a directory, adding permissions to that itself if allowed. Also returns its old mode.
fn open_dir_harder<P: ?Sized + NixPath>(
    dfd: BorrowedFd,
    path: &P,
    flags: RemoveFlags,
) -> Result<(OwnedFd, libc::mode_t)> {
    let common = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    let read = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_NOATIME;
    if !flags.contains(RemoveFlags::CHMOD) {
        let fd = openat(dfd, path, common | read, Mode::empty())?;
        let old_mode = fstat(&fd)?.st_mode;
        return Ok((fd, old_mode));
    }
    let pfd = openat(dfd, path, common | OFlag::O_PATH, Mode::empty())?;
    let (old_mode, changed) = patch_dirfd_mode(pfd.as_fd(), false)?;
    match fd_reopen(pfd.as_fd(), (common | read) & !OFlag::O_NOFOLLOW) {
        Ok(fd) => Ok((fd, old_mode)),
        Err(e) => {
            if changed {
                let _ = fchmod_opath(pfd.as_fd(), old_mode & 0o7777);
            }
            Err(e)
        }
    }
}

/// Drops a btrfs subvolume in one go. False if it is none, or if we lack the privileges and have to
/// go through it like a directory.
fn remove_subvolume(dir_fd: BorrowedFd, name: &str) -> Result<bool> {
    match btrfs_subvol_remove_at(
        dir_fd,
        name,
        BtrfsRemoveFlags::RECURSIVE | BtrfsRemoveFlags::QUOTA,
    ) {
        Ok(()) => Ok(true),
        Err(Errno::ENOTTY | Errno::EINVAL | Errno::ENOTDIR | Errno::EPERM | Errno::EACCES) => {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

enum Child {
    Done(bool),
    /// A directory whose contents have to go first.
    Directory,
}

/// Removes one entry. Mount points and, given `root_dev`, other file systems are left alone.
fn remove_child(
    fd: BorrowedFd,
    name: &CStr,
    is_dir: Option<bool>,
    flags: RemoveFlags,
    root_dev: Option<&FileStat>,
) -> Result<Child> {
    let mut is_dir = is_dir;
    let mut might_be_subvol = false;
    let subvolumes = flags.contains(RemoveFlags::SUBVOLUME);
    if is_dir.is_none() || root_dev.is_some() || (is_dir == Some(true) && subvolumes) {
        let st = fstatat_harder(fd, name, AtFlags::AT_SYMLINK_NOFOLLOW, flags)?;
        let dir = st.st_mode & libc::S_IFMT == libc::S_IFDIR;
        if dir && root_dev.is_some_and(|r| r.st_dev != st.st_dev) {
            return Ok(Child::Done(false));
        }
        is_dir = Some(dir);
        might_be_subvol = btrfs_might_be_subvol(&st);
    }
    if is_dir == Some(true) {
        let mounted = match name.to_str() {
            Ok(name) => is_mount_point_at(fd, name, 0)?,
            Err(_) => {
                let child = openat(
                    fd,
                    name,
                    OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )?;
                is_mount_point_at(child.as_fd(), "", 0)?
            }
        };
        if mounted {
            return Ok(Child::Done(false));
        }
        if subvolumes
            && might_be_subvol
            && let Ok(name) = name.to_str()
            && remove_subvolume(fd, name)?
        {
            return Ok(Child::Done(true));
        }
        return Ok(Child::Directory);
    }
    if flags.contains(RemoveFlags::ONLY_DIRECTORIES) {
        return Ok(Child::Done(false));
    }
    unlinkat_harder(fd, name, UnlinkatFlags::NoRemoveDir, flags)?;
    Ok(Child::Done(true))
}

struct Level {
    dir: Dir,
    entries: std::vec::IntoIter<Dirent>,
    /// In the directory of the level above.
    name: CString,
    old_mode: libc::mode_t,
}

fn enter(fd: OwnedFd, name: CString, old_mode: libc::mode_t, flags: RemoveFlags) -> Result<Level> {
    if !flags.contains(RemoveFlags::PHYSICAL) && is_physical_fs(&xstatfsat(fd.as_fd(), "")?) {
        log_error!(
            "Attempted to remove disk file system under \"{}\", and we can't allow that.",
            strna(fd_get_path(fd.as_fd()).ok().as_deref())
        );
        return Err(Errno::EPERM);
    }
    let mut dir = Dir::from_fd(fd)?;
    let mut entries = read_entries_all(&mut dir)?;
    entries.retain(|e| !e.is_dot_or_dot_dot());
    Ok(Level {
        dir,
        entries: entries.into_iter(),
        name,
        old_mode,
    })
}

/// Goes on after errors and returns the first one.
fn rm_rf_children_impl(
    fd: OwnedFd,
    flags: RemoveFlags,
    root_dev: Option<&FileStat>,
    old_mode: libc::mode_t,
) -> Result {
    let mut ret = Ok(());
    let mut note = |r: Result| {
        if let Err(e) = r
            && e != Errno::ENOENT
            && ret.is_ok()
        {
            ret = Err(e);
        }
    };
    let mut stack = vec![enter(fd, CString::default(), old_mode, flags)?];

    while let Some(level) = stack.last_mut() {
        if let Some(de) = level.entries.next() {
            let dfd = level.dir.as_fd();
            let is_dir = (de.kind != libc::DT_UNKNOWN).then_some(de.kind == libc::DT_DIR);
            match remove_child(dfd, &de.name, is_dir, flags, root_dev) {
                Ok(Child::Done(_)) => {}
                Err(e) => note(Err(e)),
                Ok(Child::Directory) => match open_dir_harder(dfd, de.name.as_c_str(), flags) {
                    Ok((fd, old_mode)) => stack.push(enter(fd, de.name, old_mode, flags)?),
                    Err(e) => note(Err(e)),
                },
            }
            continue;
        }

        if flags.contains(RemoveFlags::SYNCFS)
            && let Err(e) = nix::unistd::syncfs(&level.dir)
        {
            note(Err(e));
        }
        let Some(done) = stack.pop() else { break };
        match stack.last() {
            None => {
                if flags.contains(RemoveFlags::CHMOD_RESTORE) {
                    note(fchmod(&done.dir, mode(done.old_mode)));
                }
            }
            Some(parent) => {
                let parent = parent.dir.as_fd();
                match unlinkat_harder(
                    parent,
                    done.name.as_c_str(),
                    UnlinkatFlags::RemoveDir,
                    flags,
                ) {
                    Ok(()) | Err(Errno::ENOENT) => {}
                    Err(e) => {
                        note(Err(e));
                        if flags.contains(RemoveFlags::CHMOD_RESTORE) {
                            let _ = fchmod(&done.dir, mode(done.old_mode));
                        }
                    }
                }
            }
        }
    }
    ret
}

/// Empties the directory. The descriptor must be at the beginning. With `root_dev` directories on
/// other devices are left alone.
pub fn rm_rf_children(fd: OwnedFd, flags: RemoveFlags, root_dev: Option<&FileStat>) -> Result {
    let old_mode = fstat(&fd)?.st_mode;
    rm_rf_children_impl(fd, flags, root_dev, old_mode)
}

/// Removes one entry of the directory with everything in it. Returns whether it was removed.
pub fn rm_rf_child(fd: BorrowedFd, name: &str, flags: RemoveFlags) -> Result<bool> {
    if !filename_is_valid(name)
        || flags.intersects(RemoveFlags::ROOT | RemoveFlags::MISSING_OK)
        || flags.contains(RemoveFlags::ONLY_DIRECTORIES | RemoveFlags::SUBVOLUME)
    {
        return Err(Errno::EINVAL);
    }
    let name = CString::new(name).map_err(|_e| Errno::EINVAL)?;
    match remove_child(fd, &name, None, flags, None)? {
        Child::Done(removed) => Ok(removed),
        Child::Directory => {
            let (dir, old_mode) = open_dir_harder(fd, name.as_c_str(), flags)?;
            // The file system type is that of the directory, about which nobody asked.
            let q = rm_rf_children_impl(dir, flags | RemoveFlags::PHYSICAL, None, old_mode);
            unlinkat_harder(fd, name.as_c_str(), UnlinkatFlags::RemoveDir, flags)?;
            q.map(|()| true)
        }
    }
}

/// `rm -rf`, but neither for the root directory nor, without `PHYSICAL`, for real disks.
pub fn rm_rf_at(dir_fd: BorrowedFd, path: &str, flags: RemoveFlags) -> Result {
    use RemoveFlags as F;
    if flags.contains(F::ONLY_DIRECTORIES | F::SUBVOLUME) {
        return Err(Errno::EINVAL);
    }

    let is_root = match path_is_root_at(dir_fd, path) {
        // Also what a dangling symlink gives.
        Err(Errno::ENOENT) => nix::unistd::faccessat(
            dir_fd,
            path,
            nix::unistd::AccessFlags::F_OK,
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )
        .map(|()| false),
        r => r,
    };
    match is_root {
        Err(Errno::ENOENT) if flags.contains(F::MISSING_OK) => return Ok(()),
        Err(e) => {
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_ERR
            };
            log_full_errno!(
                level,
                e,
                "Failed to determine whether '{path}' is the root file system"
            );
            return Err(e);
        }
        Ok(true) => {
            log_error!("Attempted to remove entire root file system, and we can't allow that.");
            return Err(Errno::EPERM);
        }
        Ok(false) => {}
    }

    if flags.contains(F::SUBVOLUME | F::ROOT | F::PHYSICAL) {
        match remove_subvolume(dir_fd, path) {
            Ok(true) => return Ok(()),
            Err(Errno::ENOENT) if flags.contains(F::MISSING_OK) => return Ok(()),
            r => r.map(drop)?,
        }
    }

    // We may be allowed to remove a directory that we may not read.
    if flags.contains(F::ROOT | F::PHYSICAL)
        && unlinkat(dir_fd, path, UnlinkatFlags::RemoveDir).is_ok()
    {
        return Ok(());
    }

    let missing_ok = |r: Result| match r {
        Err(Errno::ENOENT) if flags.contains(F::MISSING_OK) => Ok(()),
        r => r,
    };
    match open_dir_harder(dir_fd, path, flags) {
        Ok((fd, old_mode)) => {
            let r = rm_rf_children_impl(fd, flags, None, old_mode);
            let q = if flags.contains(F::ROOT) {
                unlinkat(dir_fd, path, UnlinkatFlags::RemoveDir)
            } else {
                Ok(())
            };
            r?;
            missing_ok(q)
        }
        Err(Errno::ENOTDIR | Errno::ELOOP) => {
            if flags.contains(F::ONLY_DIRECTORIES) || !flags.contains(F::ROOT) {
                return Ok(());
            }
            if !flags.contains(F::PHYSICAL) && is_physical_fs(&xstatfsat(dir_fd, path)?) {
                log_error!(
                    "Attempted to remove files from a disk file system under \"{path}\", refusing."
                );
                return Err(Errno::EPERM);
            }
            missing_ok(unlinkat(dir_fd, path, UnlinkatFlags::NoRemoveDir))
        }
        Err(e) => missing_ok(Err(e)),
    }
}

pub fn rm_rf(path: &str, flags: RemoveFlags) -> Result {
    rm_rf_at(AT_FDCWD, path, flags)
}

/// `rm_rf_physical_and_free()`: removes the directory when dropped.
pub struct RemoveOnDrop(pub Option<String>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        use RemoveFlags as F;
        if let Some(path) = &self.0 {
            let _ = rm_rf(path, F::ROOT | F::PHYSICAL | F::MISSING_OK | F::CHMOD);
        }
    }
}

#[cfg(test)]
#[path = "tests/rm_rf.rs"]
mod tests;
