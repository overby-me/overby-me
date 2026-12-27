use std::cmp::Ordering;
use std::os::fd::{AsFd, BorrowedFd};

use nix::dir::Dir;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{FileStat, Mode, fstat, fstatat};
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::{UnlinkDeallocateFlags, unlinkat_deallocate};
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::log::{LOG_DEBUG, LOG_INFO, LOG_WARNING};
use sd_basic::time::{Usec, now, timespec_load, timestamp_is_set, usec_sub_unsigned};
use sd_basic::xattr_util::getcrtime_at;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_full};

use crate::journal_def::{HEADER_SIZE, Header};
use crate::log_ratelimit_full_errno;

struct VacuumInfo {
    usage: u64,
    filename: String,
    realtime: u64,
    /// Not known for corrupted files
    seqnum: Option<(Id128, u64)>,
}

fn vacuum_info_compare(a: &VacuumInfo, b: &VacuumInfo) -> Ordering {
    if let (Some((a_id, a_seqnum)), Some((b_id, b_seqnum))) = (&a.seqnum, &b.seqnum)
        && a_id == b_id
    {
        return a_seqnum.cmp(b_seqnum);
    }

    a.realtime
        .cmp(&b.realtime)
        .then_with(|| match (&a.seqnum, &b.seqnum) {
            (Some((a_id, _)), Some((b_id, _))) => a_id.cmp(b_id),
            _ => a.filename.cmp(&b.filename),
        })
}

/// The file may be older than its name suggests.
fn patch_realtime(fd: BorrowedFd<'_>, name: &str, st: &FileStat, realtime: u64) -> u64 {
    let timestamps = [
        (st.st_ctime, st.st_ctime_nsec),
        (st.st_atime, st.st_atime_nsec),
        (st.st_mtime, st.st_mtime_nsec),
    ];
    timestamps
        .into_iter()
        .map(|(tv_sec, tv_nsec)| timespec_load(&libc::timespec { tv_sec, tv_nsec }))
        .filter(|t| timestamp_is_set(*t))
        .chain(getcrtime_at(fd, name, libc::AT_SYMLINK_FOLLOW))
        .fold(realtime, Usec::min)
}

fn journal_file_empty(dir_fd: BorrowedFd<'_>, name: &str) -> Result<bool> {
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
    // Without the privileges for O_NOATIME that fails.
    let fd = openat(dir_fd, name, flags | OFlag::O_NOATIME, Mode::empty())
        .or_else(|_| openat(dir_fd, name, flags, Mode::empty()))?;

    if (fstat(&fd)?.st_size as u64) < HEADER_SIZE {
        return Ok(true);
    }

    let mut n_entries = [0; 8];
    if nix::sys::uio::pread(&fd, &mut n_entries, (Header::N_ENTRIES - 8) as i64)? != n_entries.len()
    {
        return Err(Errno::EIO);
    }
    Ok(u64::from_le_bytes(n_entries) == 0)
}

fn hex(s: &str) -> Option<u64> {
    // from_str_radix() accepts a sign.
    (s.len() == 16 && s.bytes().all(|c| c.is_ascii_hexdigit()))
        .then(|| u64::from_str_radix(s, 16).ok())
        .flatten()
}

/// The realtime timestamp and the sequence number in the name of an archived file,
/// NAME@SEQNUM_ID-SEQNUM-REALTIME.journal, `None` for an active one.
fn parse_archived(stem: &str) -> Option<(u64, Option<(Id128, u64)>)> {
    let (name, suffix) =
        stem.split_at_checked(stem.len().checked_sub(1 + 32 + 1 + 16 + 1 + 16)?)?;
    let mut fields = suffix.strip_prefix('@')?.split('-');
    let (id, seqnum, realtime) = (fields.next()?, fields.next()?, fields.next()?);
    if name.is_empty() || id.len() != 32 || fields.next().is_some() {
        return None;
    }
    Some((
        hex(realtime)?,
        Some((sd_id128_from_string(id).ok()?, hex(seqnum)?)),
    ))
}

/// The same for NAME@REALTIME-RANDOM.journal~, a corrupted file.
fn parse_disposed(stem: &str) -> Option<(u64, Option<(Id128, u64)>)> {
    let (name, suffix) = stem.split_at_checked(stem.len().checked_sub(1 + 16 + 1 + 16)?)?;
    let (realtime, random) = suffix.strip_prefix('@')?.split_once('-')?;
    hex(random)?;
    if name.is_empty() {
        return None;
    }
    Some((hex(realtime)?, None))
}

/// Deletes archived files, the oldest first, until the limits are met (0: no such limit).
/// Returns the realtime timestamp of the oldest archived file that is left, if any.
pub fn journal_directory_vacuum(
    directory: &str,
    max_use: u64,
    n_max_files: u64,
    max_retention_usec: Usec,
    verbose: bool,
) -> Result<Option<Usec>> {
    if max_use == 0 && max_retention_usec == 0 && n_max_files == 0 {
        return Ok(None);
    }

    let retention_limit = if max_retention_usec > 0 {
        usec_sub_unsigned(now(libc::CLOCK_REALTIME), max_retention_usec)
    } else {
        0
    };
    let level = if verbose { LOG_INFO } else { LOG_DEBUG };

    let mut dir = Dir::open(
        directory,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    let names = dir
        .iter()
        .map(|de| de.map(|de| de.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>>>()?;
    let fd = dir.as_fd();

    let (mut sum, mut freed, mut n_active_files) = (0u64, 0u64, 0u64);
    let mut list = Vec::new();

    for name in names {
        let st = match fstatat(fd, name.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(e) => {
                log_debug_errno!(e, "Failed to stat file {name} while vacuuming, ignoring");
                continue;
            }
        };
        if st.st_mode & libc::S_IFMT != libc::S_IFREG {
            continue;
        }
        let size = 512 * st.st_blocks as u64;

        let parsed = if let Some(stem) = name.strip_suffix(".journal") {
            parse_archived(stem)
        } else if let Some(stem) = name.strip_suffix(".journal~") {
            parse_disposed(stem)
        } else {
            log_debug!("Not vacuuming unknown file {name}.");
            continue;
        };
        let Some((realtime, seqnum)) = parsed else {
            // Active files stay.
            n_active_files += 1;
            sum += size;
            continue;
        };

        match journal_file_empty(fd, &name) {
            Err(e) => {
                log_debug_errno!(e, "Failed to check if {name} is empty, ignoring");
                continue;
            }
            Ok(true) => {
                match unlinkat_deallocate(fd, &name, UnlinkDeallocateFlags::empty()) {
                    Ok(()) => {
                        log_full!(
                            level,
                            "Deleted empty archived journal {directory}/{name} ({}).",
                            format_bytes(size)
                        );
                        freed += size;
                    }
                    Err(Errno::ENOENT) => {}
                    Err(e) => {
                        log_ratelimit_full_errno!(
                            LOG_WARNING,
                            e,
                            "Failed to delete empty archived journal {directory}/{name}"
                        );
                    }
                }
                continue;
            }
            Ok(false) => {}
        }

        let realtime = patch_realtime(fd, &name, &st, realtime);
        list.push(VacuumInfo {
            usage: size,
            filename: name,
            realtime,
            seqnum,
        });
        sum += size;
    }

    list.sort_by(vacuum_info_compare);

    let mut oldest = None;
    for (i, info) in list.iter().enumerate() {
        let left = n_active_files + (list.len() - i) as u64;
        if (max_retention_usec == 0 || info.realtime >= retention_limit)
            && (max_use == 0 || sum <= max_use)
            && (n_max_files == 0 || left <= n_max_files)
        {
            oldest = Some(info.realtime);
            break;
        }

        match unlinkat_deallocate(fd, &info.filename, UnlinkDeallocateFlags::empty()) {
            Ok(()) => {
                log_full!(
                    level,
                    "Deleted archived journal {directory}/{} ({}).",
                    info.filename,
                    format_bytes(info.usage)
                );
                freed += info.usage;
                sum = sum.saturating_sub(info.usage);
            }
            Err(Errno::ENOENT) => {}
            Err(e) => {
                log_ratelimit_full_errno!(
                    LOG_WARNING,
                    e,
                    "Failed to delete archived journal {directory}/{}",
                    info.filename
                );
            }
        }
    }

    log_full!(
        level,
        "Vacuuming done, freed {} of archived journals from {directory}.",
        format_bytes(freed)
    );
    Ok(oldest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let id = "0123456789abcdef0123456789abcdef";
        let archived = format!("system@{id}-0000000000000010-0005f00000000000");
        assert_eq!(
            parse_archived(&archived),
            Some((
                0x0005_f000_0000_0000,
                Some((sd_id128_from_string(id).unwrap(), 0x10))
            ))
        );
        assert_eq!(parse_archived("system"), None);
        assert_eq!(parse_archived(&archived["system".len()..]), None);
        assert_eq!(parse_archived(&archived.replace('@', "-")), None);
        assert_eq!(
            parse_disposed("system@0005f00000000000-00000000000000ff"),
            Some((0x0005_f000_0000_0000, None))
        );
        assert_eq!(
            parse_disposed("system@0005f00000000000+00000000000000ff"),
            None
        );
    }
}
