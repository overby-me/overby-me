//! `src/shared/install-file.c`

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::OnceLock;

use nix::fcntl::{OFlag, RenameFlags, openat, renameat, renameat2};
use nix::sys::stat::{Mode, fchmod, fstat};
use nix::unistd::{UnlinkatFlags, fsync, syncfs, unlinkat};
use sd_basic::btrfs_util::{btrfs_might_be_subvol, btrfs_subvol_set_read_only_fd};
use sd_basic::chattr_util::{FS_IMMUTABLE_FL, chattr_fd};
use sd_basic::env_util::secure_getenv_uint64;
use sd_basic::errno::{errno_is_ioctl_not_supported, errno_is_not_supported};
use sd_basic::fd_util::fd_reopen;
use sd_basic::fs_util::rename_noreplace;
use sd_basic::rm_rf::{RemoveFlags, rm_rf_children};
use sd_basic::sync_util::{fsync_directory_of_file, fsync_full, fsync_parent_at};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, now};
use sd_basic::{Errno, Result, log_debug_errno};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct InstallFileFlags: u32 {
        /// Replace an existing inode.
        const REPLACE = 1 << 0;
        /// Make the inode comprehensively read-only.
        const READ_ONLY = 1 << 1;
        /// fsync() file contents before moving the file in.
        const FSYNC = 1 << 2;
        /// Like `FSYNC`, but also fsync() the parent directory before and after moving the file in.
        const FSYNC_FULL = 1 << 3;
        /// syncfs() before moving the file in, fsync() the parent directory after it.
        const SYNCFS = 1 << 4;
        /// Don't fail if we cannot sync or mark read-only.
        const GRACEFUL = 1 << 5;
    }
}

/// A Btrfs subvolume is marked read-only as a whole, any other directory immutable, a regular file
/// loses its w bits, a block device gets BLKROSET. The mode of directories stays: it is pretty
/// visible inside an image, unlike the other marks.
fn fs_make_very_read_only(fd: BorrowedFd) -> Result {
    let st = fstat(fd)?;
    match st.st_mode & libc::S_IFMT {
        libc::S_IFDIR => {
            if btrfs_might_be_subvol(&st) {
                match btrfs_subvol_set_read_only_fd(fd, true) {
                    Ok(()) => return Ok(()),
                    Err(e) if !errno_is_ioctl_not_supported(e) => return Err(e),
                    Err(_) => {}
                }
            }
            chattr_fd(fd, FS_IMMUTABLE_FL, FS_IMMUTABLE_FL)?;
        }
        libc::S_IFREG => {
            if st.st_mode & 0o222 != 0 {
                fchmod(fd, Mode::from_bits_truncate(st.st_mode & 0o7555))?;
            }
        }
        libc::S_IFBLK => {
            const BLKROSET: libc::Ioctl = 0x125d;
            let ro: libc::c_int = 1;
            // SAFETY: BLKROSET reads an int through the pointer, which is valid during the call.
            Errno::result(unsafe {
                libc::ioctl(
                    std::os::fd::AsRawFd::as_raw_fd(&fd),
                    BLKROSET,
                    &raw const ro,
                )
            })?;
        }
        _ => return Err(Errno::EBADFD),
    }
    Ok(())
}

fn unlinkat_maybe_dir(dirfd: BorrowedFd, pathname: &str) -> Result {
    match unlinkat(dirfd, pathname, UnlinkatFlags::NoRemoveDir) {
        Err(Errno::EISDIR) => unlinkat(dirfd, pathname, UnlinkatFlags::RemoveDir),
        r => r,
    }
}

/// With `GRACEFUL` a failure is only logged.
fn graceful(r: Result, flags: InstallFileFlags, message: &str) -> Result {
    match r {
        Err(e) if !flags.contains(InstallFileFlags::GRACEFUL) => {
            Err(log_debug_errno!(e, "{message}"))
        }
        Err(e) => {
            log_debug_errno!(e, "{message}, ignoring");
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

/// Syncs the source as requested, and returns a descriptor of it if it is to be made read-only.
fn sync_source(
    source_atfd: BorrowedFd,
    source_name: &str,
    renames: bool,
    flags: InstallFileFlags,
) -> Result<Option<OwnedFd>> {
    use InstallFileFlags as F;

    let oflags = OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let pfd = openat(source_atfd, source_name, oflags, Mode::empty())?;
    let kind = fstat(&pfd)?.st_mode & libc::S_IFMT;

    let directory = match kind {
        libc::S_IFREG => OFlag::empty(),
        libc::S_IFDIR => OFlag::O_DIRECTORY,
        // Other inodes only exist in the directory, and have no contents on disk.
        _ => {
            if renames && flags.intersects(F::FSYNC_FULL | F::SYNCFS) {
                let r = fsync_directory_of_file(pfd.as_fd());
                graceful(r, flags, "Failed to sync source inode")?;
            }
            return Ok(None);
        }
    };

    let fd = match fd_reopen(pfd.as_fd(), OFlag::O_RDONLY | OFlag::O_CLOEXEC | directory) {
        Ok(fd) => fd,
        Err(e) => {
            graceful(Err(e), flags, "Failed to open referenced inode")?;
            return Ok(None);
        }
    };

    // Of a regular file only a single inode gets installed, no need to sync the file system.
    let r = if kind == libc::S_IFDIR && flags.contains(F::SYNCFS) {
        syncfs(&fd)
    } else if flags.intersects(F::FSYNC_FULL | F::SYNCFS) {
        fsync_full(fd.as_fd())
    } else if flags.contains(F::FSYNC) {
        fsync(&fd)
    } else {
        Ok(())
    };
    graceful(r, flags, "Failed to sync source inode")?;

    Ok(flags.contains(F::READ_ONLY).then_some(fd))
}

/// The old target may be a directory tree.
fn replace(
    source_atfd: BorrowedFd,
    source_name: &str,
    target_atfd: BorrowedFd,
    target_name: &str,
) -> Result {
    match renameat(source_atfd, source_name, target_atfd, target_name) {
        Ok(()) => return Ok(()),
        Err(Errno::EEXIST | Errno::ENOTDIR | Errno::ENOTEMPTY | Errno::EISDIR | Errno::EBUSY) => {}
        Err(e) => return Err(e),
    }

    // Before the exchange, since if we have trouble opening it we want to know before we start
    // modifying the file system.
    let oflags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let dfd = match openat(target_atfd, target_name, oflags, Mode::empty()) {
        Ok(fd) => Some(fd),
        Err(Errno::ENOTDIR) => None,
        Err(e) => return Err(e),
    };
    let empty_target = || {
        if let Some(dfd) = dfd {
            let flags = RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME | RemoveFlags::CHMOD;
            let _ = rm_rf_children(dfd, flags, None);
        }
    };

    match renameat2(
        source_atfd,
        source_name,
        target_atfd,
        target_name,
        RenameFlags::RENAME_EXCHANGE,
    ) {
        Ok(()) => {
            // What is at the source now is the old target.
            empty_target();
            unlinkat_maybe_dir(source_atfd, source_name)
                .map_err(|e| log_debug_errno!(e, "Failed to remove replaced target directory"))
        }
        Err(e) if !errno_is_not_supported(e) && e != Errno::EINVAL => Err(e),
        Err(_) => {
            empty_target();
            unlinkat_maybe_dir(target_atfd, target_name)
                .map_err(|e| log_debug_errno!(e, "Failed to remove target directory"))?;
            renameat(source_atfd, source_name, target_atfd, target_name)
        }
    }
}

/// Moves a file or directory tree into place. Without a target name nothing is renamed, and only
/// the syncing and marking read-only applied.
pub fn install_file(
    source_atfd: BorrowedFd,
    source_name: &str,
    target_atfd: BorrowedFd,
    target_name: Option<&str>,
    flags: InstallFileFlags,
) -> Result {
    use InstallFileFlags as F;

    let rofd = if flags.intersects(F::FSYNC | F::FSYNC_FULL | F::SYNCFS | F::READ_ONLY) {
        sync_source(source_atfd, source_name, target_name.is_some(), flags)?
    } else {
        None
    };

    if let Some(target_name) = target_name {
        if flags.contains(F::REPLACE) {
            replace(source_atfd, source_name, target_atfd, target_name)?;
        } else {
            rename_noreplace(source_atfd, source_name, target_atfd, target_name)?;
        }
    }

    if let Some(rofd) = rofd {
        let r = fs_make_very_read_only(rofd.as_fd());
        graceful(r, flags, "Failed to make inode read-only")?;
    }

    if flags.intersects(F::FSYNC_FULL | F::SYNCFS) {
        let r = match target_name {
            Some(target_name) => fsync_parent_at(target_atfd, target_name),
            None => fsync_parent_at(source_atfd, source_name),
        };
        graceful(r, flags, "Failed to sync inode")?;
    }
    Ok(())
}

/// `$SOURCE_DATE_EPOCH`, for reproducible output, or `USEC_INFINITY`. Read once.
pub fn parse_source_date_epoch() -> Usec {
    static CACHE: OnceLock<Usec> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let r = secure_getenv_uint64("SOURCE_DATE_EPOCH")
            .and_then(|t| t.checked_mul(USEC_PER_SEC).ok_or(Errno::ERANGE));
        match r {
            Ok(epoch) => return epoch,
            Err(Errno::ENXIO) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to parse $SOURCE_DATE_EPOCH, ignoring");
            }
        }
        USEC_INFINITY
    })
}

pub fn source_date_epoch_or_now() -> Usec {
    match parse_source_date_epoch() {
        USEC_INFINITY => now(libc::CLOCK_REALTIME),
        epoch => epoch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_basic::fd_util::AT_FDCWD;
    use sd_basic::tmpfile_util::mkdtemp_malloc;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    #[test]
    fn test_install_file() {
        use InstallFileFlags as F;
        let install =
            |from: &str, to: &str, flags| install_file(AT_FDCWD, from, AT_FDCWD, Some(to), flags);

        let p = mkdtemp_malloc(None).unwrap();
        let (a, b) = (format!("{p}/foo"), format!("{p}/bar"));

        let mut f = std::fs::File::options();
        std::io::Write::write_all(
            &mut f.create(true).write(true).mode(0o600).open(&a).unwrap(),
            b"wups\n",
        )
        .unwrap();
        let stat1 = std::fs::symlink_metadata(&a).unwrap();

        install(&a, &b, F::empty()).unwrap();
        install(&b, &a, F::FSYNC).unwrap();

        std::fs::write(&b, "ttss\n").unwrap();
        assert_eq!(install(&a, &b, F::FSYNC_FULL), Err(Errno::EEXIST));
        install(&a, &b, F::FSYNC_FULL | F::REPLACE).unwrap();

        let stat2 = std::fs::metadata(&b).unwrap();
        assert_eq!((stat1.dev(), stat1.ino()), (stat2.dev(), stat2.ino()));
        assert_ne!(stat2.mode() & 0o222, 0);

        install(&b, &a, F::FSYNC_FULL | F::REPLACE | F::READ_ONLY).unwrap();

        let stat2 = std::fs::metadata(&a).unwrap();
        assert_eq!((stat1.dev(), stat1.ino()), (stat2.dev(), stat2.ino()));
        assert_eq!(stat2.mode() & 0o222, 0);

        std::fs::create_dir_all(format!("{b}/dir")).unwrap();
        std::fs::write(format!("{b}/reg"), "").unwrap();
        nix::unistd::mkfifo(&*format!("{b}/fifo"), Mode::from_bits_truncate(0o755)).unwrap();

        assert_eq!(install(&b, &a, F::FSYNC_FULL), Err(Errno::EEXIST));
        install(&b, &a, F::FSYNC_FULL | F::REPLACE).unwrap();
        assert!(!std::fs::exists(&b).unwrap());

        // The directory with something in it is the target this time.
        std::fs::write(&b, "ttss\n").unwrap();
        assert_eq!(install(&b, &a, F::FSYNC_FULL), Err(Errno::EEXIST));
        install(&b, &a, F::FSYNC_FULL | F::REPLACE).unwrap();
        assert!(std::fs::metadata(&a).unwrap().is_file());

        std::fs::remove_dir_all(&p).unwrap();
    }
}
