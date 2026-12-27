//! `src/shared/libarchive-util.c`: libarchive, loaded at run time.
//!
//! [`ArchiveWriter`] and [`ArchiveEntry`] have the calls that writing takes, [`ArchiveReader`] and [`ReadEntry`] those
//! for reading.

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr::{NonNull, null, null_mut};

use sd_basic::log::LOG_DEBUG;
use sd_basic::user_util::{gid_is_valid, uid_is_valid};
use sd_basic::{Errno, Result, dlsym_table};

#[allow(non_camel_case_types)]
pub enum archive {}
#[allow(non_camel_case_types)]
pub enum archive_entry {}

type A = *mut archive;
type E = *mut archive_entry;
type Str = *const c_char;

pub const ARCHIVE_EOF: c_int = 1;
pub const ARCHIVE_OK: c_int = 0;
pub const ARCHIVE_WARN: c_int = -20;

pub const ARCHIVE_ENTRY_ACL_EXECUTE: c_int = 1;
pub const ARCHIVE_ENTRY_ACL_WRITE: c_int = 2;
pub const ARCHIVE_ENTRY_ACL_READ: c_int = 4;
pub const ARCHIVE_ENTRY_ACL_USER: c_int = 10001;
pub const ARCHIVE_ENTRY_ACL_USER_OBJ: c_int = 10002;
pub const ARCHIVE_ENTRY_ACL_GROUP: c_int = 10003;
pub const ARCHIVE_ENTRY_ACL_GROUP_OBJ: c_int = 10004;
pub const ARCHIVE_ENTRY_ACL_MASK: c_int = 10005;
pub const ARCHIVE_ENTRY_ACL_OTHER: c_int = 10006;
pub const ARCHIVE_ENTRY_ACL_TYPE_ACCESS: c_int = 0x100;
pub const ARCHIVE_ENTRY_ACL_TYPE_DEFAULT: c_int = 0x200;

dlsym_table! {
    /// The functions of `archive.h` and `archive_entry.h` that upstream uses.
    #[allow(non_snake_case)]
    pub struct LibArchive("libarchive.so.13") {
        archive_entry_acl_add_entry: fn(E, c_int, c_int, c_int, c_int, Str) -> c_int,
        archive_entry_acl_next:
            fn(E, c_int, *mut c_int, *mut c_int, *mut c_int, *mut c_int, *mut Str) -> c_int,
        archive_entry_acl_reset: fn(E, c_int) -> c_int,
        archive_entry_fflags: fn(E, *mut c_ulong, *mut c_ulong),
        archive_entry_filetype: fn(E) -> libc::mode_t,
        archive_entry_free: fn(E),
        archive_entry_gid: fn(E) -> i64,
        archive_entry_hardlink: fn(E) -> Str,
        archive_entry_mode: fn(E) -> libc::mode_t,
        archive_entry_mtime: fn(E) -> libc::time_t,
        archive_entry_mtime_is_set: fn(E) -> c_int,
        archive_entry_mtime_nsec: fn(E) -> c_long,
        archive_entry_new: fn() -> E,
        archive_entry_pathname: fn(E) -> Str,
        archive_entry_rdevmajor: fn(E) -> libc::dev_t,
        archive_entry_rdevminor: fn(E) -> libc::dev_t,
        archive_entry_set_ctime: fn(E, libc::time_t, c_long),
        archive_entry_set_fflags: fn(E, c_ulong, c_ulong),
        archive_entry_set_filetype: fn(E, c_uint),
        archive_entry_set_gid: fn(E, i64),
        archive_entry_set_hardlink: fn(E, Str),
        archive_entry_set_mtime: fn(E, libc::time_t, c_long),
        archive_entry_set_pathname: fn(E, Str),
        archive_entry_set_perm: fn(E, libc::mode_t),
        archive_entry_set_rdevmajor: fn(E, libc::dev_t),
        archive_entry_set_rdevminor: fn(E, libc::dev_t),
        archive_entry_set_size: fn(E, i64),
        archive_entry_set_symlink: fn(E, Str),
        archive_entry_set_uid: fn(E, i64),
        archive_entry_sparse_add_entry: fn(E, i64, i64),
        archive_entry_symlink: fn(E) -> Str,
        archive_entry_uid: fn(E) -> i64,
        archive_entry_xattr_add_entry: fn(E, Str, *const c_void, usize),
        archive_entry_xattr_next: fn(E, *mut Str, *mut *const c_void, *mut usize) -> c_int,
        archive_entry_xattr_reset: fn(E) -> c_int,
        archive_error_string: fn(A) -> Str,
        archive_read_data_into_fd: fn(A, c_int) -> c_int,
        archive_read_free: fn(A) -> c_int,
        archive_read_new: fn() -> A,
        archive_read_next_header: fn(A, *mut E) -> c_int,
        archive_read_open_fd: fn(A, c_int, usize) -> c_int,
        archive_read_support_format_cpio: fn(A) -> c_int,
        archive_read_support_format_tar: fn(A) -> c_int,
        archive_write_close: fn(A) -> c_int,
        archive_write_data: fn(A, *const c_void, usize) -> isize,
        archive_write_free: fn(A) -> c_int,
        archive_write_header: fn(A, E) -> c_int,
        archive_write_new: fn() -> A,
        archive_write_open_FILE: fn(A, *mut libc::FILE) -> c_int,
        archive_write_open_fd: fn(A, c_int) -> c_int,
        archive_write_set_format_filter_by_ext: fn(A, Str) -> c_int,
        archive_write_set_format_pax: fn(A) -> c_int,
    }
}

// Not in versions before 3.7.3, and 3.7.5, whence they are looked up on their own.
dlsym_table! {
    #[allow(non_snake_case)]
    struct LibArchive373("libarchive.so.13") {
        archive_entry_gid_is_set: fn(E) -> c_int,
        archive_entry_uid_is_set: fn(E) -> c_int,
    }
}
dlsym_table! {
    #[allow(non_snake_case)]
    struct LibArchive375("libarchive.so.13") {
        archive_entry_hardlink_is_set: fn(E) -> c_int,
    }
}

pub fn dlopen_libarchive(log_level: i32) -> Result<&'static LibArchive> {
    LibArchive::get(log_level)
}

/// A `struct archive` to write to, freed when dropped. Its errors are messages of the library.
pub struct ArchiveWriter {
    lib: &'static LibArchive,
    a: NonNull<archive>,
}

impl Drop for ArchiveWriter {
    fn drop(&mut self) {
        // SAFETY: it is ours, and not used again.
        unsafe { (self.lib.archive_write_free)(self.a.as_ptr()) };
    }
}

impl ArchiveWriter {
    pub fn new(lib: &'static LibArchive) -> Result<Self> {
        // SAFETY: takes no arguments.
        let a = NonNull::new(unsafe { (lib.archive_write_new)() }).ok_or(Errno::ENOMEM)?;
        Ok(Self { lib, a })
    }

    fn check(&self, r: c_int) -> std::result::Result<(), String> {
        if r == ARCHIVE_OK {
            return Ok(());
        }
        // SAFETY: the archive is valid until it is dropped.
        let s = unsafe { (self.lib.archive_error_string)(self.a.as_ptr()) };
        if s.is_null() {
            return Err("(null)".into());
        }
        // SAFETY: not null, and the archive owns the string until the next call, which is after we have copied it.
        let s = unsafe { CStr::from_ptr(s) };
        Err(s.to_string_lossy().into_owned())
    }

    /// By the suffix of the file name, or pax without compression.
    pub fn set_format(&self, filename: Option<&str>) -> std::result::Result<(), String> {
        let a = self.a.as_ptr();
        let Some(filename) = filename else {
            // SAFETY: the archive is valid.
            return self.check(unsafe { (self.lib.archive_write_set_format_pax)(a) });
        };
        let filename = CString::new(filename).map_err(|e| e.to_string())?;
        // SAFETY: the archive and the string are valid.
        self.check(unsafe {
            (self.lib.archive_write_set_format_filter_by_ext)(a, filename.as_ptr())
        })
    }

    /// The descriptor has to stay open as long as the archive is written to.
    pub fn open_fd(&self, fd: BorrowedFd) -> std::result::Result<(), String> {
        // SAFETY: the archive is valid.
        self.check(unsafe { (self.lib.archive_write_open_fd)(self.a.as_ptr(), fd.as_raw_fd()) })
    }

    pub fn write_header(&self, entry: &ArchiveEntry) -> std::result::Result<(), String> {
        // SAFETY: both are valid.
        self.check(unsafe {
            (self.lib.archive_write_header)(self.a.as_ptr(), entry.entry.as_ptr())
        })
    }

    pub fn write_data(&self, data: &[u8]) -> std::result::Result<(), String> {
        // SAFETY: the archive is valid, and the size is that of the slice.
        let n = unsafe {
            (self.lib.archive_write_data)(self.a.as_ptr(), data.as_ptr().cast(), data.len())
        };
        self.check(if n < 0 { -1 } else { ARCHIVE_OK })
    }

    pub fn close(&self) -> std::result::Result<(), String> {
        // SAFETY: the archive is valid.
        self.check(unsafe { (self.lib.archive_write_close)(self.a.as_ptr()) })
    }
}

/// A `struct archive_entry`, freed when dropped. The library copies all strings.
pub struct ArchiveEntry {
    lib: &'static LibArchive,
    entry: NonNull<archive_entry>,
}

impl Drop for ArchiveEntry {
    fn drop(&mut self) {
        // SAFETY: it is ours, and not used again.
        unsafe { (self.lib.archive_entry_free)(self.entry.as_ptr()) }
    }
}

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).ok().ok_or(Errno::EINVAL)
}

impl ArchiveEntry {
    pub fn new(lib: &'static LibArchive) -> Result<Self> {
        // SAFETY: takes no arguments.
        let entry = NonNull::new(unsafe { (lib.archive_entry_new)() }).ok_or(Errno::ENOMEM)?;
        Ok(Self { lib, entry })
    }

    pub fn set_pathname(&self, path: &str) -> Result {
        let path = cstring(path)?;
        // SAFETY: the entry is valid until it is dropped, and the string is copied.
        unsafe { (self.lib.archive_entry_set_pathname)(self.entry.as_ptr(), path.as_ptr()) };
        Ok(())
    }

    pub fn set_hardlink(&self, target: &str) -> Result {
        let target = cstring(target)?;
        // SAFETY: the entry is valid until it is dropped, and the string is copied.
        unsafe { (self.lib.archive_entry_set_hardlink)(self.entry.as_ptr(), target.as_ptr()) };
        Ok(())
    }

    pub fn set_symlink(&self, target: &str) -> Result {
        let target = cstring(target)?;
        // SAFETY: the entry is valid until it is dropped, and the string is copied.
        unsafe { (self.lib.archive_entry_set_symlink)(self.entry.as_ptr(), target.as_ptr()) };
        Ok(())
    }

    pub fn set_filetype(&self, mode: libc::mode_t) {
        // SAFETY: the entry is valid until it is dropped.
        unsafe { (self.lib.archive_entry_set_filetype)(self.entry.as_ptr(), mode) }
    }

    pub fn set_perm(&self, mode: libc::mode_t) {
        // SAFETY: the entry is valid until it is dropped.
        unsafe { (self.lib.archive_entry_set_perm)(self.entry.as_ptr(), mode) }
    }

    pub fn set_uid(&self, uid: libc::uid_t) {
        // SAFETY: the entry is valid until it is dropped.
        unsafe { (self.lib.archive_entry_set_uid)(self.entry.as_ptr(), uid.into()) }
    }

    pub fn set_gid(&self, gid: libc::gid_t) {
        // SAFETY: the entry is valid until it is dropped.
        unsafe { (self.lib.archive_entry_set_gid)(self.entry.as_ptr(), gid.into()) }
    }

    pub fn set_size(&self, size: u64) {
        // SAFETY: the entry is valid until it is dropped.
        unsafe { (self.lib.archive_entry_set_size)(self.entry.as_ptr(), size as i64) }
    }

    pub fn set_rdev(&self, major: u32, minor: u32) {
        // SAFETY: the entry is valid until it is dropped.
        unsafe { (self.lib.archive_entry_set_rdevmajor)(self.entry.as_ptr(), major.into()) };
        // SAFETY: the entry is valid until it is dropped.
        unsafe { (self.lib.archive_entry_set_rdevminor)(self.entry.as_ptr(), minor.into()) }
    }

    pub fn set_mtime(&self, t: &libc::statx_timestamp) {
        // SAFETY: the entry is valid until it is dropped.
        unsafe {
            (self.lib.archive_entry_set_mtime)(self.entry.as_ptr(), t.tv_sec, t.tv_nsec.into())
        }
    }

    pub fn set_ctime(&self, t: &libc::statx_timestamp) {
        // SAFETY: the entry is valid until it is dropped.
        unsafe {
            (self.lib.archive_entry_set_ctime)(self.entry.as_ptr(), t.tv_sec, t.tv_nsec.into())
        }
    }

    /// `FS_*_FL`
    pub fn set_fflags(&self, set: u32) {
        // SAFETY: the entry is valid until it is dropped.
        unsafe { (self.lib.archive_entry_set_fflags)(self.entry.as_ptr(), set.into(), 0) }
    }

    pub fn sparse_add_entry(&self, offset: i64, length: i64) {
        // SAFETY: the entry is valid until it is dropped.
        unsafe { (self.lib.archive_entry_sparse_add_entry)(self.entry.as_ptr(), offset, length) }
    }

    pub fn xattr_add_entry(&self, name: &str, value: &[u8]) -> Result {
        let name = cstring(name)?;
        // SAFETY: the entry is valid until it is dropped, the size is that of the slice, and both are copied.
        unsafe {
            (self.lib.archive_entry_xattr_add_entry)(
                self.entry.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
            )
        };
        Ok(())
    }

    /// All of them `ARCHIVE_ENTRY_ACL_*`
    pub fn acl_add_entry(&self, type_: c_int, permset: c_int, tag: c_int, id: u32) -> bool {
        // SAFETY: the entry is valid until it is dropped.
        unsafe {
            (self.lib.archive_entry_acl_add_entry)(
                self.entry.as_ptr(),
                type_,
                permset,
                tag,
                id as c_int,
                null(),
            ) == ARCHIVE_OK
        }
    }
}

/// Makes the library convert names to the character set of the environment, else those that are not ASCII are an error.
/// For the start of a program, as long as there is only one thread.
pub fn setlocale_from_environment() {
    // SAFETY: an empty string is valid, and no other thread exists.
    unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) };
}

/// A string that belongs to the library. `None` if there is none, `EILSEQ` if it is not UTF-8.
///
/// # Safety
///
/// `s` has to be null or a string that is valid during the call.
unsafe fn string(s: Str) -> Result<Option<String>> {
    if s.is_null() {
        return Ok(None);
    }
    // SAFETY: not null, else what the caller promises.
    let s = unsafe { CStr::from_ptr(s) };
    let s = s.to_str().ok().ok_or(Errno::EILSEQ)?;
    Ok(Some(s.to_owned()))
}

/// A `struct archive` to read from, freed when dropped. Its errors are messages of the library.
pub struct ArchiveReader {
    lib: &'static LibArchive,
    a: NonNull<archive>,
}

impl Drop for ArchiveReader {
    fn drop(&mut self) {
        // SAFETY: it is ours, and not used again.
        unsafe { (self.lib.archive_read_free)(self.a.as_ptr()) };
    }
}

impl ArchiveReader {
    pub fn new(lib: &'static LibArchive) -> Result<Self> {
        // SAFETY: takes no arguments.
        let a = NonNull::new(unsafe { (lib.archive_read_new)() }).ok_or(Errno::ENOMEM)?;
        Ok(Self { lib, a })
    }

    fn check(&self, r: c_int) -> std::result::Result<(), String> {
        if r == ARCHIVE_OK {
            return Ok(());
        }
        Err(self.error_string())
    }

    pub fn error_string(&self) -> String {
        // SAFETY: the archive is valid until it is dropped.
        let s = unsafe { (self.lib.archive_error_string)(self.a.as_ptr()) };
        if s.is_null() {
            return "(null)".into();
        }
        // SAFETY: not null, and the archive owns the string until the next call, which is after we have copied it.
        let s = unsafe { CStr::from_ptr(s) };
        s.to_string_lossy().into_owned()
    }

    pub fn support_format_tar(&self) -> std::result::Result<(), String> {
        // SAFETY: the archive is valid.
        self.check(unsafe { (self.lib.archive_read_support_format_tar)(self.a.as_ptr()) })
    }

    pub fn support_format_cpio(&self) -> std::result::Result<(), String> {
        // SAFETY: the archive is valid.
        self.check(unsafe { (self.lib.archive_read_support_format_cpio)(self.a.as_ptr()) })
    }

    /// The descriptor has to stay open as long as the archive is read from.
    pub fn open_fd(&self, fd: BorrowedFd, block_size: usize) -> std::result::Result<(), String> {
        let fd = fd.as_raw_fd();
        // SAFETY: the archive is valid.
        self.check(unsafe { (self.lib.archive_read_open_fd)(self.a.as_ptr(), fd, block_size) })
    }

    /// The entry, which is gone with the next call, and whether there is a warning about it in `error_string()`. `None` at
    /// the end.
    pub fn next_header(&mut self) -> std::result::Result<Option<(ReadEntry<'_>, bool)>, String> {
        let mut entry = null_mut();
        // SAFETY: the archive is valid, and the pointer is filled in.
        let r = unsafe { (self.lib.archive_read_next_header)(self.a.as_ptr(), &mut entry) };
        let entry = match (r, NonNull::new(entry)) {
            (ARCHIVE_EOF, _) => return Ok(None),
            (ARCHIVE_OK | ARCHIVE_WARN, Some(entry)) => entry,
            _ => return Err(self.error_string()),
        };
        let entry = ReadEntry {
            archive: self,
            entry,
        };
        Ok(Some((entry, r == ARCHIVE_WARN)))
    }
}

pub struct AclNext {
    pub type_: c_int,
    pub permset: c_int,
    pub tag: c_int,
    pub qual: c_int,
}

/// An entry that was read, and belongs to the archive.
pub struct ReadEntry<'a> {
    archive: &'a ArchiveReader,
    entry: NonNull<archive_entry>,
}

impl ReadEntry<'_> {
    fn lib(&self) -> &'static LibArchive {
        self.archive.lib
    }

    pub fn error_string(&self) -> String {
        self.archive.error_string()
    }

    /// Writes the contents, with holes, but without the one at the end.
    pub fn read_data_into_fd(&self, fd: BorrowedFd) -> std::result::Result<(), String> {
        let a = self.archive.a.as_ptr();
        // SAFETY: the archive is valid.
        self.archive
            .check(unsafe { (self.lib().archive_read_data_into_fd)(a, fd.as_raw_fd()) })
    }

    pub fn pathname(&self) -> Result<Option<String>> {
        // SAFETY: the entry is valid as long as the archive is borrowed.
        let s = unsafe { (self.lib().archive_entry_pathname)(self.entry.as_ptr()) };
        // SAFETY: a string of the entry.
        unsafe { string(s) }
    }

    pub fn hardlink(&self) -> Result<Option<String>> {
        // SAFETY: as for pathname().
        let s = unsafe { (self.lib().archive_entry_hardlink)(self.entry.as_ptr()) };
        // SAFETY: a string of the entry.
        unsafe { string(s) }
    }

    pub fn hardlink_is_set(&self) -> bool {
        match LibArchive375::get(LOG_DEBUG) {
            // SAFETY: as for pathname().
            Ok(lib) => unsafe { (lib.archive_entry_hardlink_is_set)(self.entry.as_ptr()) != 0 },
            Err(_) => !matches!(self.hardlink(), Ok(None)),
        }
    }

    pub fn symlink(&self) -> Result<Option<String>> {
        // SAFETY: as for pathname().
        let s = unsafe { (self.lib().archive_entry_symlink)(self.entry.as_ptr()) };
        // SAFETY: a string of the entry.
        unsafe { string(s) }
    }

    pub fn filetype(&self) -> libc::mode_t {
        // SAFETY: as for pathname().
        unsafe { (self.lib().archive_entry_filetype)(self.entry.as_ptr()) }
    }

    /// With the type.
    pub fn mode(&self) -> libc::mode_t {
        // SAFETY: as for pathname().
        unsafe { (self.lib().archive_entry_mode)(self.entry.as_ptr()) }
    }

    pub fn mtime(&self) -> Option<libc::timespec> {
        let e = self.entry.as_ptr();
        // SAFETY: as for pathname().
        if unsafe { (self.lib().archive_entry_mtime_is_set)(e) } == 0 {
            return None;
        }
        Some(libc::timespec {
            // SAFETY: as for pathname().
            tv_sec: unsafe { (self.lib().archive_entry_mtime)(e) },
            // SAFETY: as for pathname().
            tv_nsec: unsafe { (self.lib().archive_entry_mtime_nsec)(e) },
        })
    }

    pub fn uid(&self) -> Option<libc::uid_t> {
        let e = self.entry.as_ptr();
        // SAFETY: as for pathname().
        let uid = unsafe { (self.lib().archive_entry_uid)(e) } as libc::uid_t;
        let set = match LibArchive373::get(LOG_DEBUG) {
            // SAFETY: as for pathname().
            Ok(lib) => unsafe { (lib.archive_entry_uid_is_set)(e) != 0 },
            Err(_) => uid_is_valid(uid),
        };
        set.then_some(uid)
    }

    pub fn gid(&self) -> Option<libc::gid_t> {
        let e = self.entry.as_ptr();
        // SAFETY: as for pathname().
        let gid = unsafe { (self.lib().archive_entry_gid)(e) } as libc::gid_t;
        let set = match LibArchive373::get(LOG_DEBUG) {
            // SAFETY: as for pathname().
            Ok(lib) => unsafe { (lib.archive_entry_gid_is_set)(e) != 0 },
            Err(_) => gid_is_valid(gid),
        };
        set.then_some(gid)
    }

    /// Major and minor number.
    pub fn rdev(&self) -> (u32, u32) {
        let e = self.entry.as_ptr();
        // SAFETY: as for pathname().
        let major = unsafe { (self.lib().archive_entry_rdevmajor)(e) };
        // SAFETY: as for pathname().
        let minor = unsafe { (self.lib().archive_entry_rdevminor)(e) };
        (major as u32, minor as u32)
    }

    /// `FS_*_FL`
    pub fn fflags(&self) -> u32 {
        let (mut set, mut clear) = (0, 0);
        // SAFETY: as for pathname(), and both numbers are filled in.
        unsafe { (self.lib().archive_entry_fflags)(self.entry.as_ptr(), &mut set, &mut clear) };
        (set & !clear) as u32
    }

    /// Names and values, without those whose name is not UTF-8, which the kernel does not have either.
    pub fn xattrs(&self) -> Vec<(String, Vec<u8>)> {
        let e = self.entry.as_ptr();
        // SAFETY: as for pathname().
        unsafe { (self.lib().archive_entry_xattr_reset)(e) };
        let mut l = Vec::new();
        loop {
            let (mut name, mut value, mut size) = (null(), null(), 0);
            // SAFETY: as for pathname(), and all three are filled in.
            let r = unsafe {
                (self.lib().archive_entry_xattr_next)(e, &mut name, &mut value, &mut size)
            };
            if r != ARCHIVE_OK {
                return l;
            }
            // SAFETY: a string of the entry.
            let Ok(Some(name)) = (unsafe { string(name) }) else {
                continue;
            };
            let value = if value.is_null() {
                Vec::new()
            } else {
                // SAFETY: the entry has so many bytes there, and we copy them.
                unsafe { std::slice::from_raw_parts(value.cast::<u8>(), size) }.to_vec()
            };
            l.push((name, value));
        }
    }

    /// Starts from the front, and returns how many entries of the type there are.
    pub fn acl_reset(&self, type_: c_int) -> c_int {
        // SAFETY: as for pathname().
        unsafe { (self.lib().archive_entry_acl_reset)(self.entry.as_ptr(), type_) }
    }

    /// `None` at the end, `EBADMSG` for whatever may go wrong.
    pub fn acl_next(&self, type_: c_int) -> Result<Option<AclNext>> {
        let mut next = AclNext {
            type_: 0,
            permset: 0,
            tag: 0,
            qual: 0,
        };
        let mut name = null();
        // SAFETY: as for pathname(), and all of them are filled in.
        let r = unsafe {
            (self.lib().archive_entry_acl_next)(
                self.entry.as_ptr(),
                type_,
                &mut next.type_,
                &mut next.permset,
                &mut next.tag,
                &mut next.qual,
                &mut name,
            )
        };
        match r {
            ARCHIVE_EOF => Ok(None),
            ARCHIVE_OK => Ok(Some(next)),
            _ => Err(Errno::EBADMSG),
        }
    }
}
