//! Upstream's `FOREACH_DIRENT()` family is [`read_entries`], since directories are read as a whole.
//! Names may be anything, so they stay C strings until somebody needs text.

use crate::path_util::{dot_or_dot_dot, hidden_or_backup_file};
use crate::{Errno, Result};
use nix::dir::{Dir, Type};
use std::ffi::{CStr, CString};
use std::os::fd::{AsFd, BorrowedFd};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dirent {
    pub name: CString,
    pub ino: u64,
    /// `DT_REG` and so on, `DT_UNKNOWN` if the file system does not say.
    pub kind: u8,
}

/// `IFTODT()`
pub fn mode_to_dirent_type(mode: libc::mode_t) -> u8 {
    ((mode & libc::S_IFMT) >> 12) as u8
}

impl Dirent {
    /// `None` if it is not UTF-8.
    pub fn name(&self) -> Option<&str> {
        self.name.to_str().ok()
    }

    pub fn is_dot_or_dot_dot(&self) -> bool {
        self.name().is_some_and(dot_or_dot_dot)
    }

    pub fn is_hidden_or_backup(&self) -> bool {
        hidden_or_backup_file(&self.name.to_string_lossy())
    }

    pub fn ensure_type(&mut self, dir_fd: BorrowedFd) -> Result {
        if self.kind != libc::DT_UNKNOWN {
            return Ok(());
        }
        if self.is_dot_or_dot_dot() {
            self.kind = libc::DT_DIR;
            return Ok(());
        }
        let sx = statx_cstr(
            dir_fd,
            &self.name,
            libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT,
            libc::STATX_TYPE | libc::STATX_INO,
        )?;
        if sx.stx_mask & libc::STATX_TYPE == 0 {
            return Err(Errno::EUNATCH);
        }
        self.kind = mode_to_dirent_type(sx.stx_mode.into());
        if sx.stx_mask & libc::STATX_INO != 0 {
            self.ino = sx.stx_ino;
        }
        Ok(())
    }

    /// Something that might be a configuration file.
    pub fn is_file(&self) -> bool {
        matches!(self.kind, libc::DT_REG | libc::DT_LNK | libc::DT_UNKNOWN)
            && !self.is_hidden_or_backup()
    }

    pub fn is_file_with_suffix(&self, suffix: Option<&str>) -> bool {
        let name = self.name.to_bytes();
        matches!(self.kind, libc::DT_REG | libc::DT_LNK | libc::DT_UNKNOWN)
            && !name.starts_with(b".")
            && suffix.is_none_or(|s| name.ends_with(s.as_bytes()))
    }
}

/// `statx()` for a name that may not be UTF-8.
pub fn statx_cstr(dir_fd: BorrowedFd, path: &CStr, flags: i32, mask: u32) -> Result<libc::statx> {
    use std::os::fd::AsRawFd;
    // SAFETY: made of integers only, which may be zero.
    let mut sx: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: the path and the buffer outlive the call.
    Errno::result(unsafe {
        libc::statx(dir_fd.as_raw_fd(), path.as_ptr(), flags, mask, &raw mut sx)
    })?;
    Ok(sx)
}

fn kind(t: Option<Type>) -> u8 {
    match t {
        None => libc::DT_UNKNOWN,
        Some(Type::Fifo) => libc::DT_FIFO,
        Some(Type::CharacterDevice) => libc::DT_CHR,
        Some(Type::Directory) => libc::DT_DIR,
        Some(Type::BlockDevice) => libc::DT_BLK,
        Some(Type::File) => libc::DT_REG,
        Some(Type::Symlink) => libc::DT_LNK,
        Some(Type::Socket) => libc::DT_SOCK,
    }
}

/// Everything but `.` and `..`, with the type as the file system reports it.
pub fn read_entries_no_type(dir: &mut Dir) -> Result<Vec<Dirent>> {
    let mut l = Vec::new();
    for entry in dir.iter() {
        let entry = entry?;
        let de = Dirent {
            name: entry.file_name().to_owned(),
            ino: entry.ino(),
            kind: kind(entry.file_type()),
        };
        if !de.is_dot_or_dot_dot() {
            l.push(de);
        }
    }
    Ok(l)
}

/// Upstream's `FOREACH_DIRENT_ALL()`, without `.` and `..`. Types are known, and what vanished
/// meanwhile is skipped.
pub fn read_entries_all(dir: &mut Dir) -> Result<Vec<Dirent>> {
    let mut l = read_entries_no_type(dir)?;
    let mut failed = None;
    l.retain_mut(|de| match de.ensure_type(dir.as_fd()) {
        Ok(()) => true,
        Err(Errno::ENOENT) => false,
        Err(e) => {
            failed.get_or_insert(e);
            false
        }
    });
    failed.map_or(Ok(l), Err)
}

/// Upstream's `FOREACH_DIRENT()`: neither hidden nor backup files.
pub fn read_entries(dir: &mut Dir) -> Result<Vec<Dirent>> {
    let mut l = read_entries_all(dir)?;
    l.retain(|de| !de.is_hidden_or_backup());
    Ok(l)
}

#[cfg(test)]
#[path = "tests/dirent_util.rs"]
mod tests;
