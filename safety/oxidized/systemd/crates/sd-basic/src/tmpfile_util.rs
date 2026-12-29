use crate::fs_util::{link_fd, linkat_replace, open_parent_at, rename_noreplace, tmp_dir};
use crate::path_util::{
    NAME_MAX, path_extend, path_is_valid, path_join, path_simplify, path_split_prefix_filename,
};
use crate::random_util::random_u64;
use crate::selinux_util::{
    LabelContext, mac_selinux_create_file_clear, mac_selinux_create_file_prepare_at,
};
use crate::sync_util::fsync_full;
use crate::{Errno, Result, errno};
use nix::fcntl::{OFlag, openat, renameat};
use nix::sys::stat::Mode;
use nix::unistd::{UnlinkatFlags, unlinkat};
use std::ffi::CString;
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd};

/// `CLEANUP_TMPFILE_AT()`: removes the file when dropped, unless disarmed.
pub struct TmpfileCleanup<'a> {
    dir_fd: BorrowedFd<'a>,
    path: Option<String>,
}

impl<'a> TmpfileCleanup<'a> {
    pub fn new(dir_fd: BorrowedFd<'a>, path: Option<String>) -> Self {
        Self { dir_fd, path }
    }

    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    pub fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TmpfileCleanup<'_> {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = unlinkat(self.dir_fd, path.as_str(), UnlinkatFlags::NoRemoveDir);
        }
    }
}

fn open_temporary(dir_fd: BorrowedFd, path: &str) -> Result<File> {
    let flags = OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL;
    Ok(openat(dir_fd, path, flags, Mode::from_bits_truncate(0o600))?.into())
}

/// A new file next to `path`, for renaming it over that later.
pub fn fopen_temporary_at(dir_fd: BorrowedFd, path: &str) -> Result<(File, String)> {
    let t = tempfn_random(path, None)?;
    Ok((open_temporary(dir_fd, &t)?, t))
}

pub fn fopen_temporary(path: &str) -> Result<(File, String)> {
    fopen_temporary_at(crate::fd_util::AT_FDCWD, path)
}

/// The same with the security label for `target`, which the file is to be renamed to. The context is for files below another root
/// directory.
pub fn fopen_temporary_at_label(
    dir_fd: BorrowedFd,
    target: &str,
    path: &str,
    label_context: Option<&LabelContext>,
) -> Result<(File, String)> {
    mac_selinux_create_file_prepare_at(dir_fd, target, libc::S_IFREG, label_context)?;
    let r = fopen_temporary_at(dir_fd, path);
    mac_selinux_create_file_clear();
    r
}

pub fn fopen_temporary_label(
    target: &str,
    path: &str,
    label_context: Option<&LabelContext>,
) -> Result<(File, String)> {
    fopen_temporary_at_label(crate::fd_util::AT_FDCWD, target, path, label_context)
}

/// A new file in the directory `path`, by default the one for temporary files.
pub fn fopen_temporary_child_at(dir_fd: BorrowedFd, path: Option<&str>) -> Result<(File, String)> {
    let t = tempfn_random_child(path, None)?;
    Ok((open_temporary(dir_fd, &t)?, t))
}

/// mkostemp() that is not subject to the umask. The template must end in `XXXXXX`; returns the
/// name chosen.
pub fn mkostemp_safe(template: &str) -> Result<(OwnedFd, String)> {
    let mut t = CString::new(template)
        .map_err(|_e| Errno::EINVAL)?
        .into_bytes_with_nul();
    // SAFETY: the template is a writable NUL-terminated buffer.
    let fd = Errno::result(unsafe { libc::mkostemp(t.as_mut_ptr().cast(), libc::O_CLOEXEC) })?;
    // SAFETY: the descriptor is new, so nobody else owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // Upstream changes the umask instead, but that is shared with other threads.
    nix::sys::stat::fchmod(&fd, Mode::from_bits_truncate(0o600))?;
    t.pop();
    Ok((fd, String::from_utf8(t).map_err(|_e| Errno::EILSEQ)?))
}

fn tempfn_build(p: &str, pre: &str, post: &str, child: bool) -> Result<String> {
    if pre.contains('/') || post.contains('/') {
        return Err(Errno::EINVAL);
    }
    let len_add = pre.len() + post.len() + ".#".len();
    if len_add > NAME_MAX {
        return Err(Errno::EINVAL);
    }
    let (d, mut name) = if child {
        (Some(p.into()), String::new())
    } else {
        let (d, name, _) = path_split_prefix_filename(p)?;
        (d, name)
    };
    let mut n = name.len().min(NAME_MAX - len_add);
    while !name.is_char_boundary(n) {
        n -= 1;
    }
    name.truncate(n);

    let mut result = format!(".#{pre}{name}{post}");
    if let Some(mut d) = d {
        path_extend(&mut d, &[&result]);
        result = path_simplify(&d);
    }
    if path_is_valid(&result) {
        Ok(result)
    } else {
        Err(Errno::EINVAL)
    }
}

/// `/foo/bar/waldo` becomes `/foo/bar/.#<extra>waldoXXXXXX`.
pub fn tempfn_xxxxxx(p: &str, extra: Option<&str>) -> Result<String> {
    tempfn_build(p, extra.unwrap_or(""), "XXXXXX", false)
}

/// `/foo/bar/waldo` becomes `/foo/bar/.#<extra>waldobaa2a261115984a9`.
pub fn tempfn_random(p: &str, extra: Option<&str>) -> Result<String> {
    tempfn_build(
        p,
        extra.unwrap_or(""),
        &format!("{:016x}", random_u64()),
        false,
    )
}

/// `/foo/bar/waldo` becomes `/foo/bar/waldo/.#<extra>3c2b6219aa75d7d0`.
pub fn tempfn_random_child(p: Option<&str>, extra: Option<&str>) -> Result<String> {
    let p = match p {
        Some(p) => p.into(),
        None => tmp_dir()?,
    };
    tempfn_build(
        &p,
        extra.unwrap_or(""),
        &format!("{:016x}", random_u64()),
        true,
    )
}

/// A temporary file that never gets a name.
pub fn open_tmpfile_unlinkable(directory: Option<&str>, flags: OFlag) -> Result<OwnedFd> {
    let directory = match directory {
        None => tmp_dir()?,
        Some("") => return Err(Errno::EINVAL),
        Some(d) => d.into(),
    };
    let mode = Mode::from_bits_truncate(0o600);
    if let Ok(fd) = nix::fcntl::open(
        directory.as_str(),
        flags | OFlag::O_TMPFILE | OFlag::O_EXCL,
        mode,
    ) {
        return Ok(fd);
    }
    let (fd, p) = mkostemp_safe(&path_join(&[&directory, "/systemd-tmp-XXXXXX"]))?;
    let _ = nix::unistd::unlink(p.as_str());
    Ok(fd)
}

/// A file that [`link_tmpfile_at`] later moves to `target`. The path is `None` if it has no name
/// yet, which leaves nothing behind if we die.
pub fn open_tmpfile_linkable_at(
    dir_fd: BorrowedFd,
    target: &str,
    flags: OFlag,
) -> Result<(OwnedFd, Option<String>)> {
    let mode = Mode::from_bits_truncate(0o640);
    match open_parent_at(dir_fd, target, OFlag::O_TMPFILE | flags, mode) {
        Ok(fd) => return Ok((fd, None)),
        Err(e) if errno::errno_is_not_supported(e) => {}
        Err(e) => {
            log_debug_errno!(e, "Failed to use O_TMPFILE for {target}");
        }
    }
    let tmp = tempfn_random(target, None)?;
    let create = OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_NOCTTY;
    let fd = openat(dir_fd, tmp.as_str(), create | flags, mode)?;
    Ok((fd, Some(tmp)))
}

pub fn open_tmpfile_linkable(target: &str, flags: OFlag) -> Result<(OwnedFd, Option<String>)> {
    open_tmpfile_linkable_at(crate::fd_util::AT_FDCWD, target, flags)
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct LinkTmpfileFlags: u32 {
        /// Without this an existing target is `EEXIST`.
        const REPLACE = 1 << 0;
        const SYNC = 1 << 1;
    }
}

pub fn link_tmpfile_at(
    fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: Option<&str>,
    target: &str,
    flags: LinkTmpfileFlags,
) -> Result {
    let sync = flags.contains(LinkTmpfileFlags::SYNC);
    if sync {
        nix::unistd::fsync(fd)?;
    }
    match (path, flags.contains(LinkTmpfileFlags::REPLACE)) {
        (Some(path), true) => renameat(dir_fd, path, dir_fd, target)?,
        (Some(path), false) => rename_noreplace(dir_fd, path, dir_fd, target)?,
        (None, true) => linkat_replace(fd, None, dir_fd, target)?,
        (None, false) => link_fd(fd, dir_fd, target)?,
    }
    if sync {
        fsync_full(fd)?;
    }
    Ok(())
}

pub fn link_tmpfile(
    fd: BorrowedFd,
    path: Option<&str>,
    target: &str,
    flags: LinkTmpfileFlags,
) -> Result {
    link_tmpfile_at(fd, crate::fd_util::AT_FDCWD, path, target, flags)
}

/// mkdtemp(), by default in the directory for temporary files.
pub fn mkdtemp_malloc(template: Option<&str>) -> Result<String> {
    let p = match template {
        Some(t) => t.into(),
        None => path_join(&[&tmp_dir()?, "XXXXXX"]),
    };
    let mut t = CString::new(p)
        .map_err(|_e| Errno::EINVAL)?
        .into_bytes_with_nul();
    // SAFETY: the template is a writable NUL-terminated buffer.
    if unsafe { libc::mkdtemp(t.as_mut_ptr().cast()) }.is_null() {
        return Err(Errno::last());
    }
    t.pop();
    String::from_utf8(t).map_err(|_e| Errno::EILSEQ)
}

pub fn mkdtemp_open(template: Option<&str>, flags: OFlag) -> Result<(OwnedFd, String)> {
    let p = mkdtemp_malloc(template)?;
    match nix::fcntl::open(
        p.as_str(),
        flags | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok((fd, p)),
        Err(e) => {
            let _ = std::fs::remove_dir(&p);
            Err(e)
        }
    }
}

/// Finishes what was written and links the file, see [`link_tmpfile_at`].
pub fn flink_tmpfile_at(
    f: &mut File,
    dir_fd: BorrowedFd,
    path: Option<&str>,
    target: &str,
    flags: LinkTmpfileFlags,
) -> Result {
    link_tmpfile_at(f.as_fd(), dir_fd, path, target, flags)
}

#[cfg(test)]
#[path = "tests/tmpfile_util.rs"]
mod tests;
