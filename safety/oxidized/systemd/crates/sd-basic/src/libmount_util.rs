//! `src/shared/libmount-util.c`: the mount table, /etc/fstab and the names of mount flags.
//!
//! What the kernel writes and what fstab(5) describes is parsed here. The options that only userspace knows about are in a
//! file of libmount, /run/mount/utab, so the library itself reads and watches that one. Without it they are missing.

use crate::dlfcn_util::copy_string;
use crate::errno::errno_of;
use crate::fstab_util::fstab_path;
use crate::log::LOG_DEBUG;
use crate::mountpoint_util::path_get_mnt_id;
use crate::parse_util::safe_atoi;
use crate::{Errno, Result, dlsym_table};
use nix::mount::MsFlags;
use std::ffi::{c_char, c_int};
use std::fs::File;
use std::io::{Read, Seek};
use std::os::fd::{BorrowedFd, RawFd};
use std::ptr::{NonNull, null, null_mut};

pub const MS_NOSYMFOLLOW: MsFlags = MsFlags::from_bits_retain(0x100);
pub const MS_LAZYTIME: MsFlags = MsFlags::from_bits_retain(1 << 25);

/// A file system in the mount table, or in fstab, where only the fields that are there are set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MountFs {
    pub id: i32,
    pub parent: i32,
    pub devno: libc::dev_t,
    /// The directory of the file system that is mounted.
    pub root: String,
    pub target: String,
    /// Options of the mount.
    pub vfs_options: String,
    /// E.g. `shared:1 master:2`.
    pub optional_fields: String,
    pub fstype: String,
    pub source: String,
    /// Options of the file system.
    pub fs_options: String,
    /// Options only userspace knows about, or all options in fstab.
    pub user_options: String,
    /// All of them, if libmount has put them together.
    pub all_options: Option<String>,
    pub freq: i32,
    pub passno: i32,
}

impl MountFs {
    /// All options, starting with `ro` if any of them is, else with `rw`.
    pub fn options(&self) -> String {
        if let Some(options) = &self.all_options {
            return options.clone();
        }
        let mut l = merge_options(&self.vfs_options, &self.fs_options);
        if !self.user_options.is_empty() {
            if !l.is_empty() {
                l.push(',');
            }
            l.push_str(&self.user_options);
        }
        l
    }

    /// False if something else was mounted on top, so that the path leads elsewhere.
    pub fn id_matches_path(&self) -> Result<bool> {
        let path = &self.target;
        let id = path_get_mnt_id(path)
            .map_err(|e| log_debug_errno!(e, "Failed to get mount ID of '{path}'"))?;
        if id != self.id {
            log_debug!(
                "The mount IDs of '{path}' obtained by libmount and path_get_mnt_id() are different ({} vs {id}).",
                self.id
            );
        }
        Ok(id == self.id)
    }
}

fn merge_options(vfs: &str, fs: &str) -> String {
    if vfs.is_empty() || fs.is_empty() || vfs == fs {
        return if vfs.is_empty() { fs } else { vfs }.into();
    }
    let mut l: Vec<_> = vfs.split(',').chain(fs.split(',')).collect();
    // One flag from each side, as the kernel writes them. libmount leaves any further ones in place.
    let mut read_only = false;
    for _ in 0..2 {
        let Some(i) = ["rw", "ro"]
            .iter()
            .find_map(|flag| l.iter().position(|o| o == flag))
        else {
            break;
        };
        read_only |= l.remove(i) == "ro";
    }
    // Read-only wins, since it takes both to be writable.
    l.insert(0, if read_only { "ro" } else { "rw" });
    l.join(",")
}

/// Undoes the escaping of whitespace and backslashes as three octal digits.
fn unmangle(s: &[u8]) -> String {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'\\'
            && let Some(d) = s.get(i + 1..i + 4)
            && d.iter().all(|c| matches!(c, b'0'..=b'7'))
        {
            out.push(d.iter().fold(0u32, |v, c| v << 3 | u32::from(c - b'0')) as u8);
            i += 4;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn parse_mountinfo_line(line: &[u8]) -> Option<MountFs> {
    let separator = line.windows(3).position(|w| w == b" - ")?;
    let mut head = line[..separator].splitn(7, |b| *b == b' ');
    let number = |s: &[u8]| str::from_utf8(s).ok().and_then(|s| safe_atoi(s).ok());
    let (id, parent) = (number(head.next()?)?, number(head.next()?)?);
    let (major, minor) = str::from_utf8(head.next()?).ok()?.split_once(':')?;
    let devno = libc::makedev(major.parse().ok()?, minor.parse().ok()?);
    let (root, target, vfs_options) = (
        unmangle(head.next()?),
        unmangle(head.next()?),
        unmangle(head.next()?),
    );
    let optional_fields = String::from_utf8_lossy(head.next().unwrap_or_default()).into_owned();

    // The source may be empty.
    let mut tail = line[separator + 3..].splitn(3, |b| *b == b' ');
    let (fstype, source) = (unmangle(tail.next()?), unmangle(tail.next()?));
    let fs_options = unmangle(tail.next().unwrap_or_default().trim_ascii());

    Some(MountFs {
        id,
        parent,
        devno,
        root,
        target,
        vfs_options,
        optional_fields,
        fstype,
        source,
        fs_options,
        ..Default::default()
    })
}

/// The device node of the root file system, for which the kernel makes up /dev/root if it mounted
/// it itself.
fn resolve_dev_root(devno: libc::dev_t) -> Option<String> {
    let uevent = std::fs::read_to_string(format!(
        "/sys/dev/block/{}:{}/uevent",
        libc::major(devno),
        libc::minor(devno)
    ))
    .ok()?;
    let name = uevent.lines().find_map(|l| l.strip_prefix("DEVNAME="))?;
    let node = format!("/dev/{name}");
    std::path::Path::new(&node).exists().then_some(node)
}

/// The mounts in the order of the file: later ones are on top of earlier ones with the same target.
/// Lines that make no sense are skipped.
pub fn parse_mountinfo_data(data: &[u8]) -> Vec<MountFs> {
    let mut l: Vec<_> = data
        .split(|b| *b == b'\n')
        .filter_map(parse_mountinfo_line)
        .collect();
    for fs in &mut l {
        if fs.source == "/dev/root"
            && let Some(node) = resolve_dev_root(fs.devno)
        {
            fs.source = node;
        }
    }
    l
}

/// From an open /proc/self/mountinfo, which is read from its beginning.
#[expect(
    clippy::verbose_file_reads,
    reason = "the file is open already, and has no path that we know"
)]
pub fn libmount_parse_mountinfo_file(mut f: &File) -> Result<Vec<MountFs>> {
    let mut data = Vec::new();
    f.rewind()
        .and_then(|()| f.read_to_end(&mut data))
        .map_err(|e| errno_of(&e))?;
    Ok(parse_mountinfo_data(&data))
}

pub fn libmount_parse_mountinfo() -> Result<Vec<MountFs>> {
    Ok(parse_mountinfo_data(
        &std::fs::read("/proc/self/mountinfo").map_err(|e| errno_of(&e))?,
    ))
}

/// With options like `_netdev`, which mount(8) keeps in a file for the users of libmount. Only [`MountFs::options()`] has them, and none
/// of the fields with a part of the options is set if there are any.
pub fn libmount_parse_with_utab() -> Result<Vec<MountFs>> {
    // The library ignores an empty file, too. It is slower than we are, which counts if there are thousands of mounts.
    let utab = utab_path();
    if std::fs::metadata(&utab).map_or(0, |m| m.len()) == 0 {
        return libmount_parse_mountinfo();
    }
    match LibMount::get(LOG_DEBUG) {
        Ok(library) => library.parse_mtab(),
        Err(_) => libmount_parse_mountinfo(),
    }
}

/// `mnt_get_utab_path()`, which is not public
fn utab_path() -> String {
    crate::env_util::secure_getenv("LIBMOUNT_UTAB").unwrap_or_else(|| "/run/mount/utab".into())
}

enum Table {}
enum Iter {}
enum Fs {}
enum Monitor {}

const MNT_ITER_FORWARD: c_int = 0;

dlsym_table! {
    struct LibMount("libmount.so.1") {
        mnt_free_iter: fn(*mut Iter),
        mnt_free_table: fn(*mut Table),
        mnt_fs_get_devno: fn(*mut Fs) -> libc::dev_t,
        mnt_fs_get_fstype: fn(*mut Fs) -> *const c_char,
        mnt_fs_get_id: fn(*mut Fs) -> c_int,
        mnt_fs_get_options: fn(*mut Fs) -> *const c_char,
        mnt_fs_get_source: fn(*mut Fs) -> *const c_char,
        mnt_fs_get_target: fn(*mut Fs) -> *const c_char,
        mnt_init_debug: fn(c_int),
        mnt_monitor_enable_kernel: fn(*mut Monitor, c_int) -> c_int,
        mnt_monitor_enable_userspace: fn(*mut Monitor, c_int, *const c_char) -> c_int,
        mnt_monitor_get_fd: fn(*mut Monitor) -> c_int,
        mnt_monitor_next_change: fn(*mut Monitor, *mut *const c_char, *mut c_int) -> c_int,
        mnt_new_iter: fn(c_int) -> *mut Iter,
        mnt_new_monitor: fn() -> *mut Monitor,
        mnt_new_table: fn() -> *mut Table,
        mnt_table_next_fs: fn(*mut Table, *mut Iter, *mut *mut Fs) -> c_int,
        mnt_table_parse_mtab: fn(*mut Table, *const c_char) -> c_int,
        mnt_unref_monitor: fn(*mut Monitor),
    }
}

/// `EOPNOTSUPP` if there is no libmount.
pub fn dlopen_libmount(log_level: i32) -> Result {
    LibMount::get(log_level).map(drop)
}

/// The functions of the library return negative errno values.
fn check(r: c_int) -> Result<c_int> {
    if r < 0 {
        Err(Errno::from_raw(-r))
    } else {
        Ok(r)
    }
}

impl LibMount {
    /// The table of this process, with the options from utab.
    fn parse_mtab(&'static self) -> Result<Vec<MountFs>> {
        struct Parsed(&'static LibMount, NonNull<Table>, NonNull<Iter>);
        impl Drop for Parsed {
            fn drop(&mut self) {
                // SAFETY: nobody else has the iterator.
                unsafe { (self.0.mnt_free_iter)(self.2.as_ptr()) };
                // SAFETY: nor the table, and all strings from it have been copied.
                unsafe { (self.0.mnt_free_table)(self.1.as_ptr()) };
            }
        }
        // SAFETY: it takes nothing.
        let table = NonNull::new(unsafe { (self.mnt_new_table)() }).ok_or(Errno::ENOMEM)?;
        // SAFETY: a valid direction.
        let iter = unsafe { (self.mnt_new_iter)(MNT_ITER_FORWARD) };
        let Some(iter) = NonNull::new(iter) else {
            // SAFETY: only we have the table.
            unsafe { (self.mnt_free_table)(table.as_ptr()) };
            return Err(Errno::ENOMEM);
        };
        let parsed = Parsed(self, table, iter);
        // SAFETY: the table is valid, and NULL stands for the default file.
        check(unsafe { (self.mnt_table_parse_mtab)(parsed.1.as_ptr(), null()) })?;
        let mut l = Vec::new();
        loop {
            let mut fs = null_mut();
            // SAFETY: the table and its iterator are valid, and fs is one that belongs to the table.
            let r = unsafe {
                (self.mnt_table_next_fs)(parsed.1.as_ptr(), parsed.2.as_ptr(), &raw mut fs)
            };
            if check(r)? == 1 {
                return Ok(l);
            }
            // Entries without one of these are of no use to anybody.
            if let (Some(source), Some(target)) = (
                self.string(self.mnt_fs_get_source, fs),
                self.string(self.mnt_fs_get_target, fs),
            ) {
                l.push(self.mount_fs(fs, source, target));
            }
        }
    }

    fn string(
        &self,
        get: unsafe extern "C" fn(*mut Fs) -> *const c_char,
        fs: *mut Fs,
    ) -> Option<String> {
        // SAFETY: only parse_mtab() calls this, with an entry of the table that it has.
        let s = unsafe { get(fs) };
        // SAFETY: NULL or a string that belongs to the entry.
        unsafe { copy_string(s) }
    }

    /// Only copies what is asked for, since PID 1 does this for each mount whenever one of them changes.
    fn mount_fs(&self, fs: *mut Fs, source: String, target: String) -> MountFs {
        MountFs {
            // SAFETY: fs is an entry of the table that parse_mtab() has.
            id: unsafe { (self.mnt_fs_get_id)(fs) },
            // SAFETY: as above.
            devno: unsafe { (self.mnt_fs_get_devno)(fs) },
            target,
            fstype: self.string(self.mnt_fs_get_fstype, fs).unwrap_or_default(),
            source,
            all_options: Some(self.string(self.mnt_fs_get_options, fs).unwrap_or_default()),
            ..Default::default()
        }
    }
}

/// `struct libmnt_monitor`, which notices changes of the mount table and of utab.
pub struct LibMountMonitor {
    library: &'static LibMount,
    monitor: NonNull<Monitor>,
    fd: RawFd,
}

impl LibMountMonitor {
    /// Logs what fails, except for `EOPNOTSUPP`, which means that there is no libmount.
    pub fn new() -> Result<Self> {
        let library = LibMount::get(LOG_DEBUG)?;
        // SAFETY: a valid mask. The library takes it from the environment then.
        unsafe { (library.mnt_init_debug)(0) };
        // SAFETY: it takes nothing.
        let monitor = unsafe { (library.mnt_new_monitor)() };
        let monitor = NonNull::new(monitor)
            .ok_or_else(|| log_error_errno!(Errno::ENOMEM, "Out of memory"))?;
        let mut this = Self {
            library,
            monitor,
            fd: -1,
        };
        // SAFETY: the monitor is valid, here and below.
        check(unsafe { (library.mnt_monitor_enable_kernel)(monitor.as_ptr(), 1) })
            .map_err(|e| log_error_errno!(e, "Failed to enable watching of kernel mount events"))?;
        // SAFETY: NULL stands for the default file.
        check(unsafe { (library.mnt_monitor_enable_userspace)(monitor.as_ptr(), 1, null()) })
            .map_err(|e| {
                log_error_errno!(e, "Failed to enable watching of userspace mount events")
            })?;
        // SAFETY: as above.
        this.fd = check(unsafe { (library.mnt_monitor_get_fd)(monitor.as_ptr()) })
            .map_err(|e| log_error_errno!(e, "Failed to acquire watch file descriptor"))?;
        Ok(this)
    }

    /// To be watched for `EPOLLIN`.
    pub fn fd(&self) -> BorrowedFd<'_> {
        // SAFETY: new() has set it, and the library closes it in drop().
        unsafe { BorrowedFd::borrow_raw(self.fd) }
    }

    /// Takes one change. False if there is none left.
    pub fn next_change(&mut self) -> Result<bool> {
        // SAFETY: the monitor is valid, and NULL is allowed where we do not want to know.
        let r = unsafe {
            (self.library.mnt_monitor_next_change)(self.monitor.as_ptr(), null_mut(), null_mut())
        };
        Ok(check(r)? == 0)
    }
}

impl Drop for LibMountMonitor {
    fn drop(&mut self) {
        // SAFETY: it is the only reference. This closes the descriptor.
        unsafe { (self.library.mnt_unref_monitor)(self.monitor.as_ptr()) };
    }
}

/// Lines that make no sense are skipped. `ENOENT` if there is no fstab.
pub fn libmount_parse_fstab() -> Result<Vec<MountFs>> {
    let mut f = std::fs::File::open(fstab_path()).map_err(|e| errno_of(&e))?;
    let mut data = Vec::new();
    // libmount does not say why.
    std::io::Read::read_to_end(&mut f, &mut data).map_err(|_e| crate::Errno::EINVAL)?;
    Ok(parse_fstab_data(&data))
}

pub fn parse_fstab_data(data: &[u8]) -> Vec<MountFs> {
    data.split_inclusive(|b| *b == b'\n')
        .filter_map(|line| {
            let nul = line.iter().position(|b| *b == 0);
            let line = match (line.strip_suffix(b"\n"), nul) {
                // libmount takes a line for corrupted if the line break is not in the C string...
                (Some(_), Some(_)) => return None,
                (Some(line), None) => line,
                // ... unless it is the last one, which need not have any.
                (None, nul) => &line[..nul.unwrap_or(line.len())],
            };
            parse_fstab_line(line.strip_suffix(b"\r").unwrap_or(line))
        })
        .collect()
}

fn parse_fstab_line(line: &[u8]) -> Option<MountFs> {
    let blank = |b: &u8| matches!(b, b' ' | b'\t');
    let mut fields = line.split(blank).filter(|f| !f.is_empty()).peekable();
    if fields.peek()?.starts_with(b"#") {
        return None;
    }
    let source = unmangle(fields.next()?);
    let target = unmangle(fields.next()?);
    let fstype = unmangle(fields.next()?);
    let user_options = fields.next().map(unmangle).unwrap_or_default();
    let mut number = || match fields.next() {
        None => Some(0),
        // strtol(), of which libmount keeps the lower half.
        Some(f) => str::from_utf8(f)
            .ok()?
            .parse::<i64>()
            .ok()
            .map(|n| n as i32),
    };
    let (freq, passno) = (number()?, number()?);
    Some(MountFs {
        source,
        target,
        fstype,
        user_options,
        freq,
        passno,
        ..Default::default()
    })
}

/// Name, flags, and whether the name clears them.
const LINUX_MAP: &[(&str, MsFlags, bool)] = {
    use MsFlags as M;
    &[
        ("ro", M::MS_RDONLY, false),
        ("rw", M::MS_RDONLY, true),
        ("exec", M::MS_NOEXEC, true),
        ("noexec", M::MS_NOEXEC, false),
        ("suid", M::MS_NOSUID, true),
        ("nosuid", M::MS_NOSUID, false),
        ("dev", M::MS_NODEV, true),
        ("nodev", M::MS_NODEV, false),
        ("sync", M::MS_SYNCHRONOUS, false),
        ("async", M::MS_SYNCHRONOUS, true),
        ("dirsync", M::MS_DIRSYNC, false),
        ("remount", M::MS_REMOUNT, false),
        ("bind", M::MS_BIND, false),
        ("rbind", M::MS_BIND.union(M::MS_REC), false),
        ("silent", M::MS_SILENT, false),
        ("loud", M::MS_SILENT, true),
        ("move", M::MS_MOVE, false),
        ("iversion", M::MS_I_VERSION, false),
        ("noiversion", M::MS_I_VERSION, true),
        ("mand", M::MS_MANDLOCK, false),
        ("nomand", M::MS_MANDLOCK, true),
        ("atime", M::MS_NOATIME, true),
        ("noatime", M::MS_NOATIME, false),
        ("diratime", M::MS_NODIRATIME, true),
        ("nodiratime", M::MS_NODIRATIME, false),
        ("relatime", M::MS_RELATIME, false),
        ("norelatime", M::MS_RELATIME, true),
        ("strictatime", M::MS_STRICTATIME, false),
        ("nostrictatime", M::MS_STRICTATIME, true),
        ("lazytime", MS_LAZYTIME, false),
        ("nolazytime", MS_LAZYTIME, true),
        ("symfollow", MS_NOSYMFOLLOW, true),
        ("nosymfollow", MS_NOSYMFOLLOW, false),
        ("unbindable", M::MS_UNBINDABLE, false),
        ("runbindable", M::MS_UNBINDABLE.union(M::MS_REC), false),
        ("private", M::MS_PRIVATE, false),
        ("rprivate", M::MS_PRIVATE.union(M::MS_REC), false),
        ("slave", M::MS_SLAVE, false),
        ("rslave", M::MS_SLAVE.union(M::MS_REC), false),
        ("shared", M::MS_SHARED, false),
        ("rshared", M::MS_SHARED.union(M::MS_REC), false),
    ]
};

/// Applies the option to the flags. False if it is not about flags.
pub fn mount_option_apply_flag(option: &str, flags: &mut MsFlags) -> bool {
    let Some((_, id, invert)) = LINUX_MAP.iter().find(|(name, ..)| *name == option) else {
        return false;
    };
    flags.set(*id, !invert);
    true
}

/// The flags among the options.
pub fn mount_options_to_flags(options: &str) -> MsFlags {
    let mut flags = MsFlags::empty();
    for option in options.split(',') {
        mount_option_apply_flag(option, &mut flags);
    }
    flags
}

#[cfg(test)]
#[path = "tests/libmount_util.rs"]
mod tests;
