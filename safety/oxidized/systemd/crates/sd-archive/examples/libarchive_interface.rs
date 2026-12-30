//! The functions of libarchive that write 7z and ISO 9660, over ours, for its own tests: see `tests/upstream_writers.rs`. It is loaded before
//! libarchive, which still reads the archives and has the entries, and never installed. Options that ours does not have are refused.

#![allow(clippy::missing_safety_doc)]

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_void};
use std::fs::File;
use std::io::{Read, Seek};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::ptr::null;

use sd_archive::{ArchiveFormat, Entry, Writer};

const OK: c_int = 0;
const WARN: c_int = -20;
const FATAL: c_int = -30;

type P = *mut c_void;

unsafe extern "C" {
    fn archive_entry_atime(e: P) -> i64;
    fn archive_entry_atime_is_set(e: P) -> c_int;
    fn archive_entry_atime_nsec(e: P) -> c_long;
    fn archive_entry_ctime(e: P) -> i64;
    fn archive_entry_ctime_is_set(e: P) -> c_int;
    fn archive_entry_ctime_nsec(e: P) -> c_long;
    fn archive_entry_filetype(e: P) -> c_uint;
    fn archive_entry_gid(e: P) -> i64;
    fn archive_entry_hardlink(e: P) -> *const c_char;
    fn archive_entry_mode(e: P) -> c_uint;
    fn archive_entry_mtime(e: P) -> i64;
    fn archive_entry_mtime_is_set(e: P) -> c_int;
    fn archive_entry_mtime_nsec(e: P) -> c_long;
    fn archive_entry_pathname(e: P) -> *const c_char;
    fn archive_entry_rdevmajor(e: P) -> u64;
    fn archive_entry_rdevminor(e: P) -> u64;
    fn archive_entry_set_size(e: P, size: i64);
    fn archive_entry_size(e: P) -> i64;
    fn archive_entry_symlink(e: P) -> *const c_char;
    fn archive_entry_uid(e: P) -> i64;
}

/// The tests start a shell, which has no libarchive.
#[used]
#[unsafe(link_section = ".init_array")]
static ONLY_HERE: extern "C" fn() = {
    extern "C" fn only_here() {
        // SAFETY: there is no other thread yet.
        unsafe { libc::unsetenv(c"LD_PRELOAD".as_ptr()) };
    }
    only_here
};

pub struct Archive {
    /// The writer borrows it, so it goes last. One of the tests makes a thousand archives.
    out: *mut OwnedFd,
    writer: Option<Writer<'static>>,
    /// So much the entry still takes.
    left: u64,
    error: Option<CString>,
    /// Where the caller wants it in the end
    memory: (*mut u8, usize, *mut usize),
}

/// Those that are ours. libarchive's functions get the others.
static OURS: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

fn is_ours(a: *const Archive) -> bool {
    OURS.lock().unwrap().contains(&a.addr())
}

/// The function of libarchive that ours has replaced
fn original<T: Copy>(name: &CStr) -> T {
    // SAFETY: a string, and a function is as large as its address.
    let f = unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) };
    assert!(!f.is_null() && size_of::<T>() == size_of::<P>());
    // SAFETY: the caller says what type it has.
    unsafe { std::mem::transmute_copy(&f) }
}

fn string(s: *const c_char) -> Option<Vec<u8>> {
    // SAFETY: libarchive's strings end with a zero.
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_bytes().to_vec())
}

#[unsafe(no_mangle)]
pub extern "C" fn archive_write_new() -> *mut Archive {
    // SAFETY: the name is a string, and the descriptor is new.
    let out = unsafe { OwnedFd::from_raw_fd(libc::memfd_create(c"archive".as_ptr(), 0)) };
    let a = Box::into_raw(Box::new(Archive {
        out: Box::into_raw(Box::new(out)),
        writer: None,
        left: 0,
        error: None,
        memory: (std::ptr::null_mut(), 0, std::ptr::null_mut()),
    }));
    OURS.lock().unwrap().push(a.addr());
    a
}

unsafe fn set_format(a: *mut Archive, filename: &str) -> c_int {
    let a = unsafe { &mut *a };
    let format = ArchiveFormat::new(Some(filename)).unwrap();
    // SAFETY: it is there until `archive_write_free()`, which has dropped the writer before.
    let out: &'static OwnedFd = unsafe { &*a.out };
    a.writer = Some(format.open(out.as_fd()).unwrap());
    OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_set_format_7zip(a: *mut Archive) -> c_int {
    unsafe { set_format(a, "x.7z") }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_set_format_iso9660(a: *mut Archive) -> c_int {
    unsafe { set_format(a, "x.iso") }
}

/// Ours has one compression for 7z.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_set_format_option(
    _a: *mut Archive,
    _module: *const c_char,
    option: *const c_char,
    value: *const c_char,
) -> c_int {
    let is_default =
        (string(option), string(value)) == (Some(b"compression".to_vec()), Some(b"lzma1".to_vec()));
    if is_default { OK } else { FATAL }
}

#[unsafe(no_mangle)]
pub extern "C" fn archive_write_set_option(
    _a: *mut Archive,
    _module: *const c_char,
    _option: *const c_char,
    _value: *const c_char,
) -> c_int {
    FATAL
}

#[unsafe(no_mangle)]
pub extern "C" fn archive_write_set_options(_a: *mut Archive, _options: *const c_char) -> c_int {
    FATAL
}

#[unsafe(no_mangle)]
pub extern "C" fn archive_write_add_filter_none(_a: *mut Archive) -> c_int {
    OK
}

#[unsafe(no_mangle)]
pub extern "C" fn archive_write_set_bytes_per_block(_a: *mut Archive, _size: c_int) -> c_int {
    OK
}

#[unsafe(no_mangle)]
pub extern "C" fn archive_write_set_bytes_in_last_block(_a: *mut Archive, _size: c_int) -> c_int {
    OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_open_memory(
    a: *mut Archive,
    buffer: *mut u8,
    size: usize,
    used: *mut usize,
) -> c_int {
    unsafe { (*a).memory = (buffer, size, used) };
    OK
}

impl Archive {
    fn check(&mut self, r: Result<(), sd_archive::Error>) -> c_int {
        match r {
            Ok(()) => OK,
            Err(e) => {
                self.error = Some(CString::new(e.0).unwrap());
                // The library goes on after a name that it cannot convert, but systemd does not.
                FATAL
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_header(a: *mut Archive, e: P) -> c_int {
    let a = unsafe { &mut *a };
    let time = |is_set: c_int, s: i64, ns: c_long| (is_set != 0).then_some((s, ns as u32));
    let mut entry = Entry::new();
    unsafe {
        entry.pathname = string(archive_entry_pathname(e));
        entry.set_filetype(archive_entry_mode(e));
        entry.set_perm(archive_entry_mode(e));
        entry.set_size(archive_entry_size(e));
        entry.uid = Some(archive_entry_uid(e));
        entry.gid = Some(archive_entry_gid(e));
        entry.rdev = Some((
            archive_entry_rdevmajor(e) as u32,
            archive_entry_rdevminor(e) as u32,
        ));
        let is_set = archive_entry_mtime_is_set(e);
        entry.mtime = time(is_set, archive_entry_mtime(e), archive_entry_mtime_nsec(e));
        let is_set = archive_entry_atime_is_set(e);
        entry.atime = time(is_set, archive_entry_atime(e), archive_entry_atime_nsec(e));
        let is_set = archive_entry_ctime_is_set(e);
        entry.ctime = time(is_set, archive_entry_ctime(e), archive_entry_ctime_nsec(e));
        if let Some(target) = string(archive_entry_symlink(e)) {
            entry.set_symlink(&target);
        }
        if let Some(target) = string(archive_entry_hardlink(e)) {
            entry.set_hardlink(&target);
        }
        // So that its owner does not write anything. Ours cannot change it.
        if archive_entry_filetype(e) != libc::S_IFREG {
            archive_entry_set_size(e, 0);
        }
    }
    a.left = if entry.filetype() == libc::S_IFREG {
        entry.size() as u64
    } else {
        0
    };
    let Some(writer) = &mut a.writer else {
        return FATAL;
    };
    let r = writer.write_header(&entry);
    a.check(r)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_data(
    a: *mut Archive,
    data: *const u8,
    size: usize,
) -> isize {
    let a = unsafe { &mut *a };
    let n = a.left.min(size as u64);
    let Some(writer) = a.writer.as_mut().filter(|_| n > 0) else {
        return 0;
    };
    let r = writer.write_data(unsafe { std::slice::from_raw_parts(data, size) });
    if a.check(r) != OK {
        return FATAL as isize;
    }
    a.left -= n;
    n as isize
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_close(a: *mut Archive) -> c_int {
    let a = unsafe { &mut *a };
    let Some(mut writer) = a.writer.take() else {
        return OK;
    };
    let r = writer.finish();
    drop(writer);
    let r = a.check(r);
    let mut data = Vec::new();
    let mut f = File::from(unsafe { &*a.out }.try_clone().unwrap());
    f.rewind().unwrap();
    f.read_to_end(&mut data).unwrap();
    let (buffer, size, used) = a.memory;
    if !buffer.is_null() {
        if data.len() > size {
            a.error = Some(c"Buffer exhausted".to_owned());
            return FATAL;
        }
        unsafe {
            buffer.copy_from_nonoverlapping(data.as_ptr(), data.len());
            *used = data.len();
        }
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_free(a: *mut Archive) -> c_int {
    let r = unsafe { archive_write_close(a) };
    OURS.lock().unwrap().retain(|i| *i != a.addr());
    let a = unsafe { Box::from_raw(a) };
    let out = a.out;
    drop(a);
    // SAFETY: from `Box::into_raw()`, and the writer is gone.
    drop(unsafe { Box::from_raw(out) });
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_errno(a: *mut Archive) -> c_int {
    if is_ours(a) {
        return if unsafe { &(*a).error }.is_some() {
            WARN
        } else {
            0
        };
    }
    let f: unsafe extern "C" fn(*mut Archive) -> c_int = original(c"archive_errno");
    unsafe { f(a) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_error_string(a: *mut Archive) -> *const c_char {
    if is_ours(a) {
        return unsafe { &(*a).error }
            .as_ref()
            .map_or(null(), |e| e.as_ptr());
    }
    let f: unsafe extern "C" fn(*mut Archive) -> *const c_char = original(c"archive_error_string");
    unsafe { f(a) }
}
