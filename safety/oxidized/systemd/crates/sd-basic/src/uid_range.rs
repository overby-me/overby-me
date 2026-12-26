//! `src/basic/uid-range.c`: sets of UIDs or GIDs, as used by user namespaces.

use std::os::fd::BorrowedFd;

use libc::uid_t;

use crate::namespace_util::{NamespaceType, is_our_namespace, userns_enter_and_pin};
use crate::path_util::path_startswith;
use crate::stat_util::proc_mounted;
use crate::user_util::{UID_INVALID, parse_uid_range};
use crate::{Errno, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct UidRangeEntry {
    pub start: uid_t,
    pub nr: uid_t,
}

impl UidRangeEntry {
    /// The first one after the entry.
    fn end(self) -> uid_t {
        self.start + self.nr
    }
}

/// Sorted and without overlap, unless entries were added without coalescing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UidRange {
    pub entries: Vec<UidRangeEntry>,
}

/// Merges what overlaps or is adjacent.
fn uid_range_coalesce(range: &mut UidRange) {
    range.entries.sort_unstable();
    let mut merged: Vec<UidRangeEntry> = Vec::with_capacity(range.entries.len());
    for e in &range.entries {
        match merged.last_mut() {
            Some(last) if e.start <= last.end() => last.nr = last.end().max(e.end()) - last.start,
            _ => merged.push(*e),
        }
    }
    range.entries = merged;
}

pub fn uid_range_add_internal(
    range: &mut UidRange,
    start: uid_t,
    nr: uid_t,
    coalesce: bool,
) -> Result {
    if nr == 0 {
        return Ok(());
    }
    if start.checked_add(nr).is_none() {
        return Err(Errno::ERANGE);
    }
    range.entries.push(UidRangeEntry { start, nr });
    if coalesce {
        uid_range_coalesce(range);
    }
    Ok(())
}

pub fn uid_range_add(range: &mut UidRange, start: uid_t, nr: uid_t) -> Result {
    uid_range_add_internal(range, start, nr, true)
}

/// `A-B` or `A`, see [`parse_uid_range`].
pub fn uid_range_add_str_full(range: &mut UidRange, s: &str, coalesce: bool) -> Result {
    let (start, end) = parse_uid_range(s)?;
    uid_range_add_internal(range, start, end - start + 1, coalesce)
}

pub fn uid_range_add_str(range: &mut UidRange, s: &str) -> Result {
    uid_range_add_str_full(range, s, true)
}

/// The largest UID in the range that is lower than the given one, `EBUSY` if there is none.
pub fn uid_range_next_lower(range: &UidRange, uid: uid_t) -> Result<uid_t> {
    let candidate = uid.checked_sub(1).ok_or(Errno::EBUSY)?;
    let mut closest = Err(Errno::EBUSY);
    for e in &range.entries {
        let last = e.end() - 1;
        if (e.start..=last).contains(&candidate) {
            return Ok(candidate);
        }
        if last < candidate {
            closest = Ok(last);
        }
    }
    closest
}

/// Whether a single entry covers all of it.
pub fn uid_range_covers(range: &UidRange, start: uid_t, nr: uid_t) -> bool {
    if nr == 0 {
        return true;
    }
    let Some(end) = start.checked_add(nr) else {
        return false;
    };
    range
        .entries
        .iter()
        .any(|e| start >= e.start && end <= e.end())
}

pub fn uid_range_contains(range: &UidRange, uid: uid_t) -> bool {
    uid_range_covers(range, uid, 1)
}

pub fn uid_range_entries(range: &UidRange) -> usize {
    range.entries.len()
}

pub fn uid_range_size(range: &UidRange) -> u32 {
    range.entries.iter().fold(0, |n, e| n.wrapping_add(e.nr))
}

pub fn uid_range_is_empty(range: &UidRange) -> bool {
    range.entries.iter().all(|e| e.nr == 0)
}

pub fn uid_range_equal(a: &UidRange, b: &UidRange) -> bool {
    a == b
}

/// Which column of /proc/PID/uid_map or gid_map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UidRangeUsernsMode {
    UidInside,
    UidOutside,
    GidInside,
    GidOutside,
}

impl UidRangeUsernsMode {
    fn is_inside(self) -> bool {
        matches!(self, Self::UidInside | Self::GidInside)
    }

    fn file(self) -> &'static str {
        if matches!(self, Self::UidInside | Self::UidOutside) {
            "uid_map"
        } else {
            "gid_map"
        }
    }
}

/// The lines of such a file: UID inside, UID outside, and how many there are.
pub fn uid_map_parse(contents: &str) -> impl Iterator<Item = Result<(uid_t, uid_t, uid_t)>> {
    contents
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let mut fields = line.split_ascii_whitespace().map(|f| f.parse::<uid_t>());
            match [fields.next(), fields.next(), fields.next(), fields.next()] {
                [Some(Ok(base)), Some(Ok(shift)), Some(Ok(range)), None] if range > 0 => {
                    Ok((base, shift, range))
                }
                _ => Err(Errno::EBADMSG),
            }
        })
}

/// From a file, by default that of our own namespace. `EOPNOTSUPP` if the kernel has no user
/// namespaces, `ENOSYS` without /proc.
pub fn uid_range_load_userns_full(
    path: Option<&str>,
    mode: UidRangeUsernsMode,
    coalesce: bool,
) -> Result<UidRange> {
    let own = format!("/proc/self/{}", mode.file());
    let path = path.unwrap_or(&own);
    let contents = std::fs::read_to_string(path).map_err(|e| match crate::errno::errno_of(&e) {
        Errno::ENOENT if path_startswith(path, "/proc/").is_some() => {
            if proc_mounted() == Ok(true) {
                Errno::EOPNOTSUPP
            } else {
                Errno::ENOSYS
            }
        }
        e => e,
    })?;
    let mut range = UidRange::default();
    for entry in uid_map_parse(&contents) {
        let (base, shift, nr) = entry?;
        uid_range_add_internal(
            &mut range,
            if mode.is_inside() { base } else { shift },
            nr,
            false,
        )?;
    }
    if coalesce {
        uid_range_coalesce(&mut range);
    }
    Ok(range)
}

pub fn uid_range_load_userns(path: Option<&str>, mode: UidRangeUsernsMode) -> Result<UidRange> {
    uid_range_load_userns_full(path, mode, true)
}

pub fn uid_range_load_userns_by_fd_full(
    userns_fd: BorrowedFd<'_>,
    mode: UidRangeUsernsMode,
    coalesce: bool,
) -> Result<UidRange> {
    if is_our_namespace(userns_fd, NamespaceType::User)? {
        return uid_range_load_userns_full(None, mode, coalesce);
    }
    let process = userns_enter_and_pin(userns_fd)?;
    uid_range_load_userns_full(
        Some(&format!("/proc/{}/{}", process.pidref.pid, mode.file())),
        mode,
        coalesce,
    )
}

pub fn uid_range_load_userns_by_fd(
    userns_fd: BorrowedFd<'_>,
    mode: UidRangeUsernsMode,
) -> Result<UidRange> {
    uid_range_load_userns_by_fd_full(userns_fd, mode, true)
}

/// Also true for a range that starts right after an entry, like upstream.
pub fn uid_range_overlaps(range: &UidRange, start: uid_t, nr: uid_t) -> bool {
    let end = start.saturating_add(nr);
    end > start
        && range
            .entries
            .iter()
            .any(|e| start < e.end() && end >= e.start)
}

/// Drops all UIDs that are not between the two, both inclusive.
pub fn uid_range_clip(range: &mut UidRange, min: uid_t, max: uid_t) -> Result {
    if min > max {
        return Err(Errno::EINVAL);
    }
    range.entries.retain_mut(|e| {
        if e.end() <= min || e.start > max {
            return false;
        }
        let start = e.start.max(min);
        let end = if e.end() <= max { e.end() } else { max + 1 };
        *e = UidRangeEntry {
            start,
            nr: end - start,
        };
        true
    });
    Ok(())
}

/// Splits all entries into ones of the given size, and drops what is left over.
pub fn uid_range_partition(range: &mut UidRange, size: uid_t) {
    range.entries = range
        .entries
        .iter()
        .flat_map(|e| {
            (0..e.nr / size).map(|i| UidRangeEntry {
                start: e.start + i * size,
                nr: size,
            })
        })
        .collect();
}

pub fn uid_range_remove(range: &mut UidRange, start: uid_t, size: uid_t) {
    if size == 0 {
        return;
    }
    let end = start.saturating_add(size);
    range.entries = range
        .entries
        .iter()
        .flat_map(|e| {
            let before = (e.start, e.end().min(start));
            let after = (e.start.max(end), e.end());
            [before, after]
        })
        .filter(|(start, end)| start < end)
        .map(|(start, end)| UidRangeEntry {
            start,
            nr: end - start,
        })
        .collect();
}

/// Maps a UID of one range to the UID at the same place in the other. Neither may be coalesced.
/// `ESRCH` if it is not in the range.
pub fn uid_range_translate(from: &UidRange, to: &UidRange, uid: uid_t) -> Result<uid_t> {
    from.entries
        .iter()
        .zip(&to.entries)
        .find(|(e, _)| uid >= e.start && uid < e.end())
        .map(|(e, to)| to.start + (uid - e.start))
        .ok_or(Errno::ESRCH)
}

/// Maps a UID, or GID, from outside of a user namespace to the one it has inside.
pub fn uid_range_translate_userns_fd(
    userns_fd: BorrowedFd<'_>,
    mode: UidRangeUsernsMode,
    uid: uid_t,
) -> Result<uid_t> {
    let outside = uid_range_load_userns_by_fd_full(userns_fd, mode, false)?;
    let inside_mode = match mode {
        UidRangeUsernsMode::UidOutside => UidRangeUsernsMode::UidInside,
        UidRangeUsernsMode::GidOutside => UidRangeUsernsMode::GidInside,
        _ => return Err(Errno::EINVAL),
    };
    let inside = uid_range_load_userns_by_fd_full(userns_fd, inside_mode, false)?;
    uid_range_translate(&outside, &inside, uid)
}

/// Whom root in the user namespace of a process is outside of it. `ENOPKG` if the kernel has no
/// user namespaces, `ENOSYS` without /proc, `ENOMSG` if root is not mapped.
pub fn uid_map_search_root(pid: libc::pid_t, mode: UidRangeUsernsMode) -> Result<uid_t> {
    let contents = match std::fs::read_to_string(format!("/proc/{pid}/{}", mode.file())) {
        Ok(c) => c,
        Err(e) => {
            return Err(match (crate::errno::errno_of(&e), proc_mounted()) {
                (Errno::ENOENT, Ok(true)) => Errno::ENOPKG,
                (Errno::ENOENT, Ok(false)) => Errno::ENOSYS,
                (e, _) => e,
            });
        }
    };
    for entry in uid_map_parse(&contents) {
        let (base, shift, _) = entry?;
        if base == 0 {
            return Ok(shift);
        }
    }
    Err(Errno::ENOMSG)
}

/// The lowest one, `UID_INVALID` if there is none.
pub fn uid_range_base(range: &UidRange) -> uid_t {
    range
        .entries
        .iter()
        .find(|e| e.nr > 0)
        .map_or(UID_INVALID, |e| e.start)
}

#[cfg(test)]
#[path = "tests/uid_range.rs"]
mod tests;
