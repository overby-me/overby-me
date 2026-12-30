//! What upstream's `src/shared/tar-util.c` asks libarchive for. `$LIBARCHIVE` is the path of libarchive.so.13.

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use sd_basic::dlfcn_util::Library;
use sd_basic::log::LOG_ERR;

use crate::{Dump, New, memfd, rewind};

type P = *mut c_void;
type Str = *const c_char;

macro_rules! functions {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)+) => {
        #[allow(non_snake_case)]
        pub struct LibArchive { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?),+ }

        impl LibArchive {
            fn load(library: Library) -> Self {
                Self { $($name: {
                    let p = library.symbol(stringify!($name), LOG_ERR).unwrap();
                    // SAFETY: the declarations are those of the headers.
                    unsafe { std::mem::transmute::<P, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(p) }
                }),+ }
            }
        }
    };
}

functions! {
    archive_entry_acl_add_entry: fn(P, c_int, c_int, c_int, c_int, Str) -> c_int;
    archive_entry_acl_next: fn(P, c_int, *mut c_int, *mut c_int, *mut c_int, *mut c_int, *mut Str) -> c_int;
    archive_entry_acl_reset: fn(P, c_int) -> c_int;
    archive_entry_fflags: fn(P, *mut c_ulong, *mut c_ulong);
    archive_entry_free: fn(P);
    archive_entry_gid: fn(P) -> i64;
    archive_entry_gid_is_set: fn(P) -> c_int;
    archive_entry_hardlink: fn(P) -> Str;
    archive_entry_hardlink_is_set: fn(P) -> c_int;
    archive_entry_mode: fn(P) -> c_uint;
    archive_entry_mtime: fn(P) -> i64;
    archive_entry_mtime_is_set: fn(P) -> c_int;
    archive_entry_mtime_nsec: fn(P) -> c_long;
    archive_entry_new: fn() -> P;
    archive_entry_pathname: fn(P) -> Str;
    archive_entry_rdevmajor: fn(P) -> u64;
    archive_entry_rdevminor: fn(P) -> u64;
    archive_entry_set_ctime: fn(P, i64, c_long);
    archive_entry_set_fflags: fn(P, c_ulong, c_ulong);
    archive_entry_set_filetype: fn(P, c_uint);
    archive_entry_set_gid: fn(P, i64);
    archive_entry_set_hardlink: fn(P, Str);
    archive_entry_set_mtime: fn(P, i64, c_long);
    archive_entry_set_pathname: fn(P, Str);
    archive_entry_set_perm: fn(P, c_uint);
    archive_entry_set_rdevmajor: fn(P, u64);
    archive_entry_set_rdevminor: fn(P, u64);
    archive_entry_set_size: fn(P, i64);
    archive_entry_set_symlink: fn(P, Str);
    archive_entry_set_uid: fn(P, i64);
    archive_entry_sparse_add_entry: fn(P, i64, i64);
    archive_entry_symlink: fn(P) -> Str;
    archive_entry_uid: fn(P) -> i64;
    archive_entry_uid_is_set: fn(P) -> c_int;
    archive_entry_xattr_add_entry: fn(P, Str, *const u8, usize);
    archive_entry_xattr_next: fn(P, *mut Str, *mut *const u8, *mut usize) -> c_int;
    archive_entry_xattr_reset: fn(P) -> c_int;
    archive_error_string: fn(P) -> Str;
    archive_read_data: fn(P, *mut u8, usize) -> isize;
    archive_read_data_into_fd: fn(P, c_int) -> c_int;
    archive_read_free: fn(P) -> c_int;
    archive_read_new: fn() -> P;
    archive_read_next_header: fn(P, *mut P) -> c_int;
    archive_read_open_fd: fn(P, c_int, usize) -> c_int;
    archive_read_support_filter_all: fn(P) -> c_int;
    archive_read_support_format_cpio: fn(P) -> c_int;
    archive_read_support_format_raw: fn(P) -> c_int;
    archive_read_support_format_iso9660: fn(P) -> c_int;
    archive_read_support_format_tar: fn(P) -> c_int;
    archive_read_support_format_zip: fn(P) -> c_int;
    archive_write_close: fn(P) -> c_int;
    archive_write_data: fn(P, *const u8, usize) -> isize;
    archive_write_free: fn(P) -> c_int;
    archive_write_header: fn(P, P) -> c_int;
    archive_write_new: fn() -> P;
    archive_write_open_fd: fn(P, c_int) -> c_int;
    archive_write_set_format_filter_by_ext: fn(P, Str) -> c_int;
    archive_write_set_format_pax: fn(P) -> c_int;
}

const EOF: c_int = 1;
const WARN: c_int = -20;

pub fn library() -> &'static LibArchive {
    static LIBRARY: OnceLock<LibArchive> = OnceLock::new();
    LIBRARY.get_or_init(|| {
        let path =
            std::env::var("LIBARCHIVE").expect("$LIBARCHIVE is the path of libarchive.so.13");
        LibArchive::load(Library::open_verbose(&path, LOG_ERR).unwrap())
    })
}

/// # Safety
///
/// Null, or a string.
unsafe fn bytes(s: Str) -> Option<Vec<u8>> {
    // SAFETY: as the caller says.
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_bytes().to_vec())
}

#[expect(
    clippy::multiple_unsafe_ops_per_block,
    clippy::undocumented_unsafe_blocks,
    reason = "every call is one of the library with handles that it gave out before, and are still valid"
)]
impl LibArchive {
    fn error(&self, a: P) -> String {
        let s = unsafe { bytes((self.archive_error_string)(a)) };
        s.map_or_else(
            || "(null)".into(),
            |s| String::from_utf8_lossy(&s).into_owned(),
        )
    }

    /// What a file contains that may be compressed. `None` if it cannot be read, or is larger than anything that is looked at.
    pub fn plain(&self, file: &OwnedFd) -> Option<Vec<u8>> {
        let mut out = vec![0; 64 << 20];
        unsafe {
            let a = (self.archive_read_new)();
            (self.archive_read_support_filter_all)(a);
            (self.archive_read_support_format_raw)(a);
            let mut e = null_mut();
            let mut n = -1;
            if (self.archive_read_open_fd)(a, file.as_raw_fd(), 65536) == 0
                && (self.archive_read_next_header)(a, &mut e) == 0
            {
                n = (self.archive_read_data)(a, out.as_mut_ptr(), out.len());
            }
            (self.archive_read_free)(a);
            out.truncate(usize::try_from(n).ok().filter(|n| *n < out.len())?);
            out.shrink_to_fit();
        }
        Some(out)
    }

    pub fn read(&self, file: &OwnedFd) -> Vec<Dump> {
        self.read_formats(file, |a| unsafe {
            (self.archive_read_support_format_tar)(a);
            (self.archive_read_support_format_cpio)(a);
        })
    }

    pub fn read_zip(&self, file: &OwnedFd) -> Vec<Dump> {
        self.read_formats(file, |a| unsafe {
            (self.archive_read_support_format_zip)(a);
        })
    }

    /// Of an ISO 9660 image
    pub fn read_image(&self, file: &OwnedFd) -> Vec<Dump> {
        self.read_formats(file, |a| unsafe {
            (self.archive_read_support_format_iso9660)(a);
        })
    }

    fn read_formats(&self, file: &OwnedFd, support: impl Fn(P)) -> Vec<Dump> {
        let mut l = Vec::new();
        unsafe {
            let a = (self.archive_read_new)();
            support(a);
            if (self.archive_read_open_fd)(a, file.as_raw_fd(), 65536) != 0 {
                l.push(Dump::Error(self.error(a)));
            } else {
                loop {
                    let mut e = null_mut();
                    let r = (self.archive_read_next_header)(a, &mut e);
                    if r == EOF {
                        break;
                    }
                    if r != 0 && r != WARN {
                        l.push(Dump::Error(self.error(a)));
                        break;
                    }
                    l.push(self.dump(e, (r == WARN).then(|| self.error(a))));
                    if l.last().is_some_and(Dump::has_contents) {
                        let out = memfd();
                        let r = (self.archive_read_data_into_fd)(a, out.as_raw_fd());
                        let error = (r != 0).then(|| self.error(a));
                        let failed = error.is_some();
                        l.push(Dump::contents(out, error));
                        if failed {
                            break;
                        }
                    }
                }
            }
            (self.archive_read_free)(a);
        }
        l
    }

    unsafe fn dump(&self, e: P, warning: Option<String>) -> Dump {
        unsafe {
            let (mut set, mut clear) = (0, 0);
            (self.archive_entry_fflags)(e, &mut set, &mut clear);
            let mut xattrs = Vec::new();
            (self.archive_entry_xattr_reset)(e);
            loop {
                let (mut name, mut value, mut size) = (null(), null(), 0);
                if (self.archive_entry_xattr_next)(e, &mut name, &mut value, &mut size) != 0 {
                    break;
                }
                let value = std::slice::from_raw_parts(value, size).to_vec();
                xattrs.push((bytes(name).unwrap(), value));
            }
            let acls = [0x100, 0x200].map(|type_| {
                if (self.archive_entry_acl_reset)(e, type_) == 0 {
                    return None;
                }
                let mut l = Vec::new();
                loop {
                    let (mut t, mut permset, mut tag, mut id, mut name) = (0, 0, 0, 0, null());
                    let r = (self.archive_entry_acl_next)(
                        e,
                        type_,
                        &mut t,
                        &mut permset,
                        &mut tag,
                        &mut id,
                        &mut name,
                    );
                    if r == EOF {
                        return Some(l);
                    }
                    l.push((tag, permset, id));
                }
            });
            Dump::Entry {
                warning,
                pathname: bytes((self.archive_entry_pathname)(e)),
                is_hardlink: (self.archive_entry_hardlink_is_set)(e) != 0,
                hardlink: bytes((self.archive_entry_hardlink)(e)),
                // The second link to a symlink in a cpio archive is both here.
                symlink: bytes((self.archive_entry_symlink)(e))
                    .filter(|_| (self.archive_entry_hardlink_is_set)(e) == 0),
                mode: (self.archive_entry_mode)(e),
                mtime: ((self.archive_entry_mtime_is_set)(e) != 0).then(|| {
                    let ns = (self.archive_entry_mtime_nsec)(e);
                    ((self.archive_entry_mtime)(e), ns as u32)
                }),
                uid: ((self.archive_entry_uid_is_set)(e) != 0).then(|| (self.archive_entry_uid)(e)),
                gid: ((self.archive_entry_gid_is_set)(e) != 0).then(|| (self.archive_entry_gid)(e)),
                rdev: (
                    (self.archive_entry_rdevmajor)(e) as u32,
                    (self.archive_entry_rdevminor)(e) as u32,
                ),
                fflags: (set as u32, clear as u32),
                xattrs,
                acls,
            }
        }
    }

    /// The archive, and the message if something fails. Goes on until then.
    pub fn write(&self, format: Option<&str>, entries: &[New]) -> (Vec<u8>, Option<String>) {
        let out = memfd();
        let mut error = None;
        unsafe {
            let a = (self.archive_write_new)();
            let r = match format {
                None => (self.archive_write_set_format_pax)(a),
                Some(f) => {
                    let f = CString::new(f).unwrap();
                    (self.archive_write_set_format_filter_by_ext)(a, f.as_ptr())
                }
            };
            if r != 0 {
                error = Some(self.error(a));
            } else {
                assert_eq!((self.archive_write_open_fd)(a, out.as_raw_fd()), 0);
                for new in entries {
                    let e = self.entry(new);
                    let r = (self.archive_write_header)(a, e);
                    (self.archive_entry_free)(e);
                    let mut bad = r != 0;
                    for piece in new.data.chunks(65536) {
                        bad = bad || (self.archive_write_data)(a, piece.as_ptr(), piece.len()) < 0;
                    }
                    if bad {
                        error = Some(self.error(a));
                        break;
                    }
                }
                if error.is_none() && (self.archive_write_close)(a) != 0 {
                    error = Some(self.error(a));
                }
            }
            (self.archive_write_free)(a);
        }
        (rewind(out), error)
    }

    unsafe fn entry(&self, new: &New) -> P {
        let string = |s: &[u8]| CString::new(s).unwrap();
        unsafe {
            let e = (self.archive_entry_new)();
            (self.archive_entry_set_pathname)(e, string(&new.pathname).as_ptr());
            if let Some(target) = &new.hardlink {
                (self.archive_entry_set_hardlink)(e, string(target).as_ptr());
                return e;
            }
            (self.archive_entry_set_filetype)(e, new.mode);
            if new.symlink.is_none() {
                (self.archive_entry_set_perm)(e, new.mode);
            }
            (self.archive_entry_set_uid)(e, new.uid.into());
            (self.archive_entry_set_gid)(e, new.gid.into());
            if let Some(size) = new.size {
                (self.archive_entry_set_size)(e, size);
            }
            if let Some((major, minor)) = new.rdev {
                (self.archive_entry_set_rdevmajor)(e, major.into());
                (self.archive_entry_set_rdevminor)(e, minor.into());
            }
            (self.archive_entry_set_mtime)(e, new.mtime.0, new.mtime.1.into());
            (self.archive_entry_set_ctime)(e, new.ctime.0, new.ctime.1.into());
            if let Some(target) = &new.symlink {
                (self.archive_entry_set_symlink)(e, string(target).as_ptr());
            }
            for (is_default, tag, permset, id) in &new.acl {
                let type_ = if *is_default { 0x200 } else { 0x100 };
                let (permset, id) = (i32::from(*permset), *id as c_int);
                (self.archive_entry_acl_add_entry)(e, type_, permset, *tag, id, null());
            }
            for (name, value) in &new.xattrs {
                let name = string(name);
                (self.archive_entry_xattr_add_entry)(e, name.as_ptr(), value.as_ptr(), value.len());
            }
            for (offset, length) in &new.sparse {
                (self.archive_entry_sparse_add_entry)(e, *offset, *length);
            }
            if new.fflags != 0 {
                (self.archive_entry_set_fflags)(e, new.fflags.into(), 0);
            }
            e
        }
    }
}
