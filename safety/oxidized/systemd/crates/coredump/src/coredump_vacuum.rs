//! `src/coredump/coredump-vacuum.c`: deletes old core files.

use std::collections::HashMap;
use std::os::fd::BorrowedFd;

use nix::dir::Dir;
use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::{FileStat, Mode, fstat, fstatat};
use nix::sys::statvfs::fstatvfs;
use sd_basic::fs_util::{UnlinkDeallocateFlags, unlinkat_deallocate};
use sd_basic::memory_util::page_size;
use sd_basic::stat_util::stat_inode_same;
use sd_basic::user_util::parse_uid;
use sd_basic::{Errno, Result, log_error_errno, log_info, log_warning_errno};

const COREDUMP_DIR: &str = "/var/lib/systemd/coredump";

const DEFAULT_MAX_USE_LOWER: u64 = 1024 * 1024;
const DEFAULT_MAX_USE_UPPER: u64 = 4 * 1024 * 1024 * 1024;
const DEFAULT_KEEP_FREE_UPPER: u64 = 4 * 1024 * 1024 * 1024;
const DEFAULT_KEEP_FREE: u64 = 1024 * 1024;

struct VacuumCandidate {
    n_files: u32,
    oldest_file: String,
    oldest_mtime: (i64, i64),
}

fn page_align(n: u64) -> u64 {
    n.checked_next_multiple_of(page_size() as u64)
        .unwrap_or(u64::MAX)
}

/// From `core.COMM.UID.BOOTID.PID.TIMESTAMP`
fn uid_from_file_name(filename: &str) -> Result<libc::uid_t> {
    let mut parts = filename
        .strip_prefix("core.")
        .ok_or(Errno::EINVAL)?
        .splitn(3, '.');
    let (_comm, uid, _rest) = (
        parts.next(),
        parts.next(),
        parts.next().ok_or(Errno::EINVAL)?,
    );
    parse_uid(uid.ok_or(Errno::EINVAL)?)
}

fn vacuum_necessary(fd: BorrowedFd<'_>, sum: u64, keep_free: u64, max_use: u64) -> bool {
    let (mut fs_size, mut fs_free) = (0, u64::MAX);
    if let Ok(sv) = fstatvfs(fd) {
        fs_size = sv.fragment_size() * sv.blocks();
        fs_free = sv.fragment_size() * sv.blocks_free();
    }

    let max_use = if max_use != u64::MAX {
        page_align(max_use)
    } else if fs_size > 0 {
        page_align(fs_size / 10).clamp(DEFAULT_MAX_USE_LOWER, DEFAULT_MAX_USE_UPPER)
    } else {
        DEFAULT_MAX_USE_LOWER
    };
    if max_use > 0 && sum > max_use {
        return true;
    }

    let keep_free = if keep_free != u64::MAX {
        page_align(keep_free)
    } else if fs_size > 0 {
        page_align(fs_size * 3 / 20).min(DEFAULT_KEEP_FREE_UPPER)
    } else {
        DEFAULT_KEEP_FREE
    };
    keep_free > 0 && fs_free < keep_free
}

/// Deletes the oldest file of the user with the most core files until the limits are kept. `exclude_fd` is a file
/// that must stay. This differs from what is done for journal files, where the rate of messages is limited.
pub fn coredump_vacuum(exclude_fd: Option<BorrowedFd<'_>>, keep_free: u64, max_use: u64) -> Result {
    if keep_free == 0 && max_use == 0 {
        return Ok(());
    }

    let exclude_st: Option<FileStat> = exclude_fd
        .map(fstat)
        .transpose()
        .map_err(|e| log_error_errno!(e, "Failed to fstat()"))?;
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    let mut d = match Dir::open(COREDUMP_DIR, flags, Mode::empty()) {
        Ok(d) => d,
        Err(Errno::ENOENT) => return Ok(()),
        Err(e) => return Err(log_error_errno!(e, "Can't open coredump directory")),
    };

    loop {
        let mut h: HashMap<libc::uid_t, VacuumCandidate> = HashMap::new();
        let mut worst: Option<libc::uid_t> = None;
        let mut sum = 0;

        // Dropping the iterator rewinds the directory.
        let names: Vec<_> = d
            .iter()
            .map(|de| de.map(|de| de.file_name().to_owned()))
            .collect::<Result<_>>()
            .map_err(|e| log_error_errno!(e, "Failed to read directory"))?;
        for name in names {
            let name = name.to_string_lossy();
            let Ok(uid) = uid_from_file_name(&name) else {
                continue;
            };
            let flags = AtFlags::AT_NO_AUTOMOUNT | AtFlags::AT_SYMLINK_NOFOLLOW;
            let st = match fstatat(&d, &*name, flags) {
                Ok(st) => st,
                Err(Errno::ENOENT) => continue,
                Err(e) => {
                    log_warning_errno!(e, "Failed to stat {COREDUMP_DIR}/{name}");
                    continue;
                }
            };
            if st.st_mode & libc::S_IFMT != libc::S_IFREG
                || exclude_st.as_ref().is_some_and(|e| stat_inode_same(e, &st))
            {
                continue;
            }

            let t = (st.st_mtime, st.st_mtime_nsec);
            let c = h.entry(uid).or_insert_with(|| VacuumCandidate {
                n_files: 0,
                oldest_file: name.to_string(),
                oldest_mtime: t,
            });
            if t < c.oldest_mtime {
                c.oldest_file = name.into_owned();
                c.oldest_mtime = t;
            }
            c.n_files += 1;

            let c = &h[&uid];
            let worse = worst.is_none_or(|w| {
                let w = &h[&w];
                w.n_files < c.n_files || (w.n_files == c.n_files && c.oldest_mtime < w.oldest_mtime)
            });
            if worse {
                worst = Some(uid);
            }
            sum += st.st_blocks as u64 * 512;
        }

        let Some(worst) = worst.and_then(|uid| h.remove(&uid)) else {
            return Ok(());
        };
        let dir_fd = std::os::fd::AsFd::as_fd(&d);
        if !vacuum_necessary(dir_fd, sum, keep_free, max_use) {
            return Ok(());
        }
        match unlinkat_deallocate(dir_fd, &worst.oldest_file, UnlinkDeallocateFlags::empty()) {
            Err(Errno::ENOENT) => {}
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to remove file {}",
                    worst.oldest_file
                ));
            }
            Ok(()) => log_info!("Removed old coredump {}.", worst.oldest_file),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uid_from_name() {
        let ok = "core.foo.1000.0123456789abcdef0123456789abcdef.12.1700000000000000.zst";
        assert_eq!(uid_from_file_name(ok), Ok(1000));
        for bad in [
            "",
            "core",
            "core.",
            "core.foo",
            "core.foo.1000",
            "core.foo.bar.baz",
            "foo.bar.0.x",
        ] {
            assert!(uid_from_file_name(bad).is_err(), "{bad}");
        }
    }
}
