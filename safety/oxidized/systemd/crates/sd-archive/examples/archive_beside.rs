//! Preloaded into libarchive's own test program, see `tests/upstream.rs`. Where a test reads a tar or cpio archive, or writes pax or ZIP, ours does the
//! same beside the library. Everything that ours has a say in is compared: what kind of result it is, the text of an error, the entries, the contents,
//! and the archive that was written. So a test that passes would do so with ours alone, as long as there is no difference. Never installed.
//!
//! `$ARCHIVE_BESIDE_TRACE` is a file that gets a line for every archive, and for every difference.

#![allow(clippy::missing_safety_doc)]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, OsStr, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use sd_archive::{AclEntry, AclTag, AclType, ArchiveFormat, Entry, Reader, Writer, for_tests};

type P = *mut c_void;
type Str = *const c_char;

const OK: c_int = 0;
const EOF: c_int = 1;
const WARN: c_int = -20;
const FATAL: c_int = -30;

const FORMAT_MASK: c_int = 0xff_0000;
const CPIO: c_int = 0x1_0000;
const TAR: c_int = 0x3_0000;
const PAX: c_int = 0x3_0002;
const PAX_RESTRICTED: c_int = 0x3_0003;
const ZIP: c_int = 0x5_0000;

/// The library's function with this name. `F` has to be its type.
fn original<F: Copy>(name: &CStr) -> F {
    assert_eq!(size_of::<F>(), size_of::<P>());
    // SAFETY: the name is a string.
    let p = unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) };
    assert!(!p.is_null(), "{name:?} is not in the library");
    // SAFETY: the declarations are those of the headers, and a pointer to a function is as large as this one.
    unsafe { std::mem::transmute_copy(&p) }
}

macro_rules! functions {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)+) => {
        struct Library { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?),+ }

        fn c() -> &'static Library {
            static LIBRARY: OnceLock<Library> = OnceLock::new();
            LIBRARY.get_or_init(|| Library { $($name: {
                original(CStr::from_bytes_with_nul(concat!(stringify!($name), "\0").as_bytes()).unwrap())
            }),+ })
        }
    };
}

functions! {
    archive_entry_acl_add_entry: fn(P, c_int, c_int, c_int, c_int, Str) -> c_int;
    archive_entry_acl_clear: fn(P);
    archive_entry_acl_from_text: fn(P, Str, c_int) -> c_int;
    archive_entry_acl_next: fn(P, c_int, *mut c_int, *mut c_int, *mut c_int, *mut c_int, *mut Str) -> c_int;
    archive_entry_acl_reset: fn(P, c_int) -> c_int;
    archive_entry_acl_types: fn(P) -> c_int;
    archive_entry_atime_is_set: fn(P) -> c_int;
    archive_entry_birthtime_is_set: fn(P) -> c_int;
    archive_entry_ctime: fn(P) -> i64;
    archive_entry_ctime_is_set: fn(P) -> c_int;
    archive_entry_ctime_nsec: fn(P) -> c_long;
    archive_entry_dev: fn(P) -> u64;
    archive_entry_fflags: fn(P, *mut c_ulong, *mut c_ulong);
    archive_entry_filetype_is_set: fn(P) -> c_int;
    archive_entry_gid: fn(P) -> i64;
    archive_entry_gid_is_set: fn(P) -> c_int;
    archive_entry_gname: fn(P) -> Str;
    archive_entry_hardlink: fn(P) -> Str;
    archive_entry_hardlink_is_set: fn(P) -> c_int;
    archive_entry_ino: fn(P) -> i64;
    archive_entry_mac_metadata: fn(P, *mut usize) -> *const c_void;
    archive_entry_mode: fn(P) -> c_uint;
    archive_entry_new: fn() -> P;
    archive_entry_free: fn(P);
    archive_entry_mtime: fn(P) -> i64;
    archive_entry_mtime_is_set: fn(P) -> c_int;
    archive_entry_mtime_nsec: fn(P) -> c_long;
    archive_entry_nlink: fn(P) -> c_uint;
    archive_entry_pathname: fn(P) -> Str;
    archive_entry_perm_is_set: fn(P) -> c_int;
    archive_entry_rdevmajor: fn(P) -> u64;
    archive_entry_rdevminor: fn(P) -> u64;
    archive_entry_size: fn(P) -> i64;
    archive_entry_size_is_set: fn(P) -> c_int;
    archive_entry_sparse_next: fn(P, *mut i64, *mut i64) -> c_int;
    archive_entry_sparse_reset: fn(P) -> c_int;
    archive_entry_symlink: fn(P) -> Str;
    archive_entry_uid: fn(P) -> i64;
    archive_entry_uid_is_set: fn(P) -> c_int;
    archive_entry_uname: fn(P) -> Str;
    archive_entry_xattr_next: fn(P, *mut Str, *mut *const u8, *mut usize) -> c_int;
    archive_entry_xattr_reset: fn(P) -> c_int;
    archive_error_string: fn(P) -> Str;
    archive_filter_code: fn(P, c_int) -> c_int;
    archive_format: fn(P) -> c_int;
    archive_read_close: fn(P) -> c_int;
    archive_read_data: fn(P, *mut u8, usize) -> isize;
    archive_read_data_block: fn(P, *mut *const u8, *mut usize, *mut i64) -> c_int;
    archive_read_data_into_fd: fn(P, c_int) -> c_int;
    archive_read_free: fn(P) -> c_int;
    archive_read_new: fn() -> P;
    archive_read_next_header: fn(P, *mut P) -> c_int;
    archive_read_next_header2: fn(P, P) -> c_int;
    archive_read_open_fd: fn(P, c_int, usize) -> c_int;
    archive_read_open_filename: fn(P, Str, usize) -> c_int;
    archive_read_open_filenames: fn(P, *const Str, usize) -> c_int;
    archive_read_open_memory: fn(P, *const u8, usize) -> c_int;
    archive_read_open_memory2: fn(P, *const u8, usize, usize) -> c_int;
    archive_read_support_filter_all: fn(P) -> c_int;
    archive_read_support_format_cpio: fn(P) -> c_int;
    archive_read_support_format_raw: fn(P) -> c_int;
    archive_read_support_format_tar: fn(P) -> c_int;
    archive_read_support_format_zip: fn(P) -> c_int;
    archive_write_close: fn(P) -> c_int;
    archive_write_data: fn(P, *const u8, usize) -> isize;
    archive_write_free: fn(P) -> c_int;
    archive_write_header: fn(P, P) -> c_int;
    archive_write_new: fn() -> P;
    archive_write_open_fd: fn(P, c_int) -> c_int;
    archive_write_open_filename: fn(P, Str) -> c_int;
    archive_write_open_memory: fn(P, *mut u8, usize, *mut usize) -> c_int;
}

fn trace(line: &str) {
    if let Some(path) = std::env::var_os("ARCHIVE_BESIDE_TRACE") {
        let mut file = File::options()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        file.write_all(format!("{line}\n").as_bytes()).unwrap();
    }
}

fn difference(what: &str, ours: impl std::fmt::Debug, theirs: impl std::fmt::Debug) {
    let short = |s: String| s.chars().take(600).collect::<String>();
    let line = format!(
        "difference: {what}: ours {}, theirs {}",
        short(format!("{ours:?}")),
        short(format!("{theirs:?}"))
    );
    eprintln!("{line}");
    trace(&line);
}

fn compare<T: PartialEq + std::fmt::Debug>(what: &str, ours: T, theirs: T) {
    if ours != theirs {
        difference(what, ours, theirs);
    }
}

/// # Safety
///
/// NULL, or a string.
unsafe fn bytes(s: Str) -> Option<Vec<u8>> {
    // SAFETY: up to the caller.
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_bytes().to_vec())
}

fn message(a: P) -> String {
    // SAFETY: an archive of the library.
    let s = unsafe { bytes((c().archive_error_string)(a)) };
    s.map_or_else(
        || "(null)".into(),
        |s| String::from_utf8_lossy(&s).into_owned(),
    )
}

fn memfd(contents: &[u8]) -> OwnedFd {
    // SAFETY: the name is a string.
    let fd = unsafe { libc::memfd_create(c"archive".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0);
    // SAFETY: it is new, and nobody else has it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let file = File::from(fd);
    file.write_all_at(contents, 0).unwrap();
    file.into()
}

/// All of a file, whatever its offset is.
fn contents(fd: c_int) -> Vec<u8> {
    std::fs::read(format!("/proc/self/fd/{fd}")).unwrap()
}

/// # Safety
///
/// Whoever gets it must not use it for longer than there is an `fd`.
unsafe fn borrow(fd: &OwnedFd) -> BorrowedFd<'static> {
    // SAFETY: up to the caller.
    unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) }
}

const MAX_UNPACKED: usize = 1 << 28;

/// Without compression, which is not the business of this crate. `None` if something is wrong with that.
fn unpack(data: &[u8]) -> Option<Vec<u8>> {
    if data.is_empty() {
        return Some(Vec::new());
    }
    let c = c();
    let mut out = Vec::new();
    let mut buffer = vec![0; 1 << 20];
    // SAFETY: an archive of our own, and buffers with their sizes.
    unsafe {
        let a = (c.archive_read_new)();
        (c.archive_read_support_filter_all)(a);
        (c.archive_read_support_format_raw)(a);
        let mut entry = null_mut();
        let mut n = -1;
        if (c.archive_read_open_memory)(a, data.as_ptr(), data.len()) == OK
            && (c.archive_read_next_header)(a, &mut entry) == OK
        {
            loop {
                n = (c.archive_read_data)(a, buffer.as_mut_ptr(), buffer.len());
                let Ok(n @ 1..) = usize::try_from(n) else {
                    break;
                };
                out.extend_from_slice(&buffer[..n]);
                // One of the tests has a file that contains itself.
                if out.len() > MAX_UNPACKED {
                    break;
                }
            }
        }
        (c.archive_read_free)(a);
        (n == 0).then_some(out)
    }
}

type Acl = Option<AclEntries>;

#[derive(Clone, PartialEq)]
struct Text(Vec<u8>);

impl std::fmt::Debug for Text {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "\"{}\"", self.0.escape_ascii())
    }
}

type AclEntries = Vec<(c_int, c_int, c_int)>;

/// What ours says about an entry
#[derive(Debug, PartialEq)]
struct Fields {
    pathname: Option<Text>,
    is_hardlink: bool,
    hardlink: Option<Text>,
    symlink: Option<Text>,
    mode: u32,
    size: Option<i64>,
    mtime: Option<(i64, u32)>,
    uid: Option<i64>,
    gid: Option<i64>,
    rdev: (u32, u32),
    fflags: (u32, u32),
    xattrs: Vec<(Text, Text)>,
    acls: [Acl; 2],
}

const TAGS: [(c_int, AclTag); 6] = [
    (10001, AclTag::User),
    (10002, AclTag::UserObj),
    (10003, AclTag::Group),
    (10004, AclTag::GroupObj),
    (10005, AclTag::Mask),
    (10006, AclTag::Other),
];
const ACL_TYPES: [(c_int, AclType); 2] = [(0x100, AclType::Access), (0x200, AclType::Default)];

fn our_acl(e: &Entry, type_: AclType) -> Acl {
    let entry = |e: AclEntry| {
        let tag = TAGS.iter().find(|(_, tag)| *tag == e.tag).unwrap().0;
        (tag, e.permset.into(), e.id)
    };
    Some(e.acl(type_)?.into_iter().map(entry).collect())
}

fn ours(e: &Entry) -> Fields {
    Fields {
        pathname: e.pathname.clone().map(Text),
        is_hardlink: e.is_hardlink(),
        hardlink: e.hardlink().map(|s| Text(s.to_vec())),
        symlink: e.symlink().map(|s| Text(s.to_vec())),
        mode: e.mode,
        size: for_tests::size(e),
        mtime: e.mtime,
        uid: e.uid,
        gid: e.gid,
        rdev: e.rdev.unwrap_or_default(),
        fflags: e.fflags,
        xattrs: e
            .xattrs()
            .map(|(n, v)| (Text(n.to_vec()), Text(v.to_vec())))
            .collect(),
        acls: ACL_TYPES.map(|(_, type_)| our_acl(e, type_)),
    }
}

/// Entries of an ACL, with their names. `None` if it is only the mode.
unsafe fn acl_entries(e: P, type_: c_int) -> Option<Vec<(c_int, c_int, c_int, Option<Vec<u8>>)>> {
    let mut l = Vec::new();
    // SAFETY: an entry of the library, and places for the results.
    unsafe {
        if (c().archive_entry_acl_reset)(e, type_) == 0 {
            return None;
        }
        loop {
            let (mut t, mut permset, mut tag, mut id, mut name) = (0, 0, 0, 0, null());
            let r = (c().archive_entry_acl_next)(
                e,
                type_,
                &mut t,
                &mut permset,
                &mut tag,
                &mut id,
                &mut name,
            );
            if r != OK {
                return Some(l);
            }
            l.push((tag, permset, id, bytes(name)));
        }
    }
}

unsafe fn xattrs(e: P) -> Vec<(Text, Text)> {
    let mut l = Vec::new();
    // SAFETY: as above.
    unsafe {
        (c().archive_entry_xattr_reset)(e);
        loop {
            let (mut name, mut value, mut size) = (null(), null(), 0);
            if (c().archive_entry_xattr_next)(e, &mut name, &mut value, &mut size) != OK {
                return l;
            }
            let value = if size == 0 {
                &[]
            } else {
                std::slice::from_raw_parts(value, size)
            };
            l.push((Text(bytes(name).unwrap()), Text(value.to_vec())));
        }
    }
}

/// The library remembers where it is in the lists of an entry, so nobody may be in the middle of one.
unsafe fn theirs(e: P) -> Fields {
    let c = c();
    // SAFETY: an entry of the library, and places for the results.
    unsafe {
        let (mut set, mut clear) = (0, 0);
        (c.archive_entry_fflags)(e, &mut set, &mut clear);
        let is_hardlink = (c.archive_entry_hardlink_is_set)(e) != 0;
        Fields {
            pathname: bytes((c.archive_entry_pathname)(e)).map(Text),
            is_hardlink,
            hardlink: bytes((c.archive_entry_hardlink)(e)).map(Text),
            // The second link to a symlink in a cpio archive is both here.
            symlink: bytes((c.archive_entry_symlink)(e))
                .filter(|_| !is_hardlink)
                .map(Text),
            mode: (c.archive_entry_mode)(e),
            size: ((c.archive_entry_size_is_set)(e) != 0).then(|| (c.archive_entry_size)(e)),
            mtime: ((c.archive_entry_mtime_is_set)(e) != 0).then(|| {
                (
                    (c.archive_entry_mtime)(e),
                    (c.archive_entry_mtime_nsec)(e) as u32,
                )
            }),
            uid: ((c.archive_entry_uid_is_set)(e) != 0).then(|| (c.archive_entry_uid)(e)),
            gid: ((c.archive_entry_gid_is_set)(e) != 0).then(|| (c.archive_entry_gid)(e)),
            rdev: (
                (c.archive_entry_rdevmajor)(e) as u32,
                (c.archive_entry_rdevminor)(e) as u32,
            ),
            fflags: (set as u32, clear as u32),
            xattrs: xattrs(e),
            acls: ACL_TYPES.map(|(type_, _)| {
                let entries = acl_entries(e, type_)?.into_iter();
                Some(
                    entries
                        .map(|(tag, permset, id, _)| (tag, permset, id))
                        .collect(),
                )
            }),
        }
    }
}

fn compare_fields(ours: Fields, theirs: Fields) {
    macro_rules! each {
        ($($field:ident)+) => { $(compare(stringify!($field), ours.$field, theirs.$field);)+ };
    }
    each!(pathname is_hardlink hardlink symlink mode size mtime uid gid rdev fflags xattrs acls);
}

/// Contents of an entry as far as the test has read them, since it matters for what comes next how far that is.
#[derive(Default)]
struct Contents {
    /// Offsets and data, without what is in the holes.
    pieces: Vec<(i64, Vec<u8>)>,
    /// Where they end, or an error.
    end: Option<Result<i64, String>>,
    /// How far the test has read.
    position: i64,
}

impl Contents {
    /// Lets ours read until it has as much as that, or to the end.
    fn advance(&mut self, reader: &mut Reader<'_>, until: Option<i64>) {
        while self.end.is_none()
            && until.is_none_or(|n| self.pieces.last().map_or(0, piece_end) < n)
        {
            match for_tests::read_block(reader) {
                Ok((offset, Some(data))) => match self.pieces.last_mut() {
                    Some(last) if piece_end(last) == offset => last.1.extend_from_slice(data),
                    _ => self.pieces.push((offset, data.to_vec())),
                },
                Ok((end, None)) => self.end = Some(Ok(end)),
                Err(e) => self.end = Some(Err(e.0)),
            }
        }
    }

    /// Data and zeros, as far as there is anything.
    fn read(&self, offset: i64, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        let mut end = self
            .end
            .as_ref()
            .and_then(|end| end.clone().ok())
            .unwrap_or(0);
        for piece in &self.pieces {
            let (o, data) = piece;
            end = end.max(piece_end(piece));
            let from = offset.max(*o);
            let to = (offset + len as i64).min(piece_end(piece));
            if from < to {
                out[(from - offset) as usize..(to - offset) as usize]
                    .copy_from_slice(&data[(from - o) as usize..(to - o) as usize]);
            }
        }
        out.truncate((end - offset).clamp(0, len as i64) as usize);
        out
    }

    fn has_data(&self, from: i64, to: i64) -> bool {
        self.pieces
            .iter()
            .any(|p| from.max(p.0) < to.min(piece_end(p)))
    }

    fn compare(&self, what: &str, offset: i64, theirs: &[u8]) {
        let ours = self.read(offset, theirs.len());
        if ours != theirs {
            let at = ours.iter().zip(theirs).position(|(a, b)| a != b);
            difference(what, (offset, ours.len(), at), theirs.len());
        }
    }

    fn compare_error(&mut self, reader: &mut Reader<'_>, theirs: String) {
        self.advance(reader, None);
        let ours = self.end.clone().unwrap().err();
        compare(
            "error of data",
            ours.map(comparable),
            Some(comparable(theirs)),
        );
    }
}

fn piece_end(piece: &(i64, Vec<u8>)) -> i64 {
    piece.0 + piece.1.len() as i64
}

struct Reading {
    /// This has to go before the file.
    reader: Option<Reader<'static>>,
    plain: OwnedFd,
    is_first: bool,
    contents: Option<Contents>,
}

enum Target {
    Memory(*const u8, *const usize),
    File(PathBuf),
    Fd(c_int),
}

struct Writing {
    writer: Writer<'static>,
    file: OwnedFd,
    target: Target,
    is_compressed: bool,
    is_zip: bool,
    /// What the entries have that ours does not write, since systemd never sets it.
    others: Vec<&'static str>,
    /// Nothing is written any more.
    is_over: bool,
}

/// An entry that a test has made, of which ours only has the ACLs. For the mode it asks the library, which is changed in other ways as well.
#[derive(Default)]
struct WithAcl {
    entry: Entry,
    /// Those that the test has not looked at since it began to.
    rest: Option<(c_int, AclEntries)>,
}

#[derive(Default)]
struct State {
    entries: HashMap<usize, WithAcl>,
    reading: HashMap<usize, Reading>,
    writing: HashMap<usize, Writing>,
    /// Those with options, of which ours has none.
    with_options: HashSet<usize>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

fn state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    STATE.with_borrow_mut(f)
}

/// Another archive may have been in the same place before.
fn forget(a: P) -> P {
    state(|s| {
        s.reading.remove(&a.addr());
        s.writing.remove(&a.addr());
        s.with_options.remove(&a.addr());
    });
    a
}

// Reading

fn read_beside(a: P, result: c_int, data: impl FnOnce() -> Option<Vec<u8>>) -> c_int {
    if state(|s| s.with_options.contains(&a.addr())) {
        return result;
    }
    // SAFETY: an archive of the library, which looks for a format when it is opened.
    let is_refused = result != OK && unsafe { (c().archive_format)(a) } == 0;
    if (result == OK || is_refused)
        && let Some(plain) = data().and_then(|data| unpack(&data))
    {
        let plain = memfd(&plain);
        if is_refused {
            compare_refusals(&plain);
            return result;
        }
        let reading = Reading {
            reader: None,
            plain,
            is_first: true,
            contents: None,
        };
        state(|s| s.reading.insert(a.addr(), reading));
    }
    result
}

unsafe fn slice<'a>(data: *const u8, len: usize) -> &'a [u8] {
    if len == 0 {
        return &[];
    }
    // SAFETY: up to the caller.
    unsafe { std::slice::from_raw_parts(data, len) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_read_new() -> P {
    // SAFETY: no arguments.
    forget(unsafe { (c().archive_read_new)() })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_read_open_memory(a: P, data: *const u8, len: usize) -> c_int {
    // SAFETY: up to the caller, as in all of these.
    unsafe {
        let r = (c().archive_read_open_memory)(a, data, len);
        read_beside(a, r, || Some(slice(data, len).to_vec()))
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_read_open_memory2(
    a: P,
    data: *const u8,
    len: usize,
    block: usize,
) -> c_int {
    // SAFETY: up to the caller.
    unsafe {
        let r = (c().archive_read_open_memory2)(a, data, len, block);
        read_beside(a, r, || Some(slice(data, len).to_vec()))
    }
}

/// Functions of the tests themselves, which give the data through callbacks.
macro_rules! read_open_memory {
    ($($name:ident)+) => { $(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(a: P, data: *const u8, len: usize, block: usize) -> c_int {
            let original: unsafe extern "C" fn(P, *const u8, usize, usize) -> c_int =
                original(CStr::from_bytes_with_nul(concat!(stringify!($name), "\0").as_bytes()).unwrap());
            // SAFETY: up to the caller.
            unsafe {
                let r = original(a, data, len, block);
                read_beside(a, r, || Some(slice(data, len).to_vec()))
            }
        }
    )+ };
}

read_open_memory!(read_open_memory read_open_memory_minimal read_open_memory_seek);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_read_open_filename(a: P, name: Str, block: usize) -> c_int {
    // SAFETY: up to the caller.
    unsafe {
        let r = (c().archive_read_open_filename)(a, name, block);
        match bytes(name) {
            Some(name) if !name.is_empty() => {
                read_beside(a, r, || std::fs::read(OsStr::from_bytes(&name)).ok())
            }
            _ => r,
        }
    }
}

/// Several files are the parts of one archive, which systemd never has.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_read_open_filenames(
    a: P,
    names: *const Str,
    block: usize,
) -> c_int {
    // SAFETY: up to the caller. The last one is NULL.
    unsafe {
        let r = (c().archive_read_open_filenames)(a, names, block);
        if names.is_null() || (*names).is_null() || !(*names.add(1)).is_null() {
            return r;
        }
        let name = bytes(*names).unwrap();
        read_beside(a, r, || std::fs::read(OsStr::from_bytes(&name)).ok())
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_read_open_fd(a: P, fd: c_int, block: usize) -> c_int {
    // SAFETY: up to the caller.
    unsafe {
        let start = libc::lseek(fd, 0, libc::SEEK_CUR);
        let r = (c().archive_read_open_fd)(a, fd, block);
        match usize::try_from(start) {
            Ok(start) => read_beside(a, r, || Some(contents(fd).split_off(start))),
            Err(_) => r,
        }
    }
}

/// The text of an error, or of a warning. What is missing of a file does not depend on how much of it was read in one piece, but both numbers of this
/// message do.
fn comparable(text: String) -> String {
    let numbers = || {
        let rest = text.strip_prefix("Truncated input file (needed ")?;
        let (needed, rest) = rest.split_once(" bytes, only ")?;
        let available = rest.strip_suffix(" available)")?;
        Some(needed.parse::<i64>().ok()? - available.parse::<i64>().ok()?)
    };
    match numbers() {
        Some(missing) => format!("Truncated input file ({missing} bytes are missing)"),
        None => text,
    }
}

/// How bad a result is, for which ours has fewer words: at the first error it is over, so it does not matter how bad that is. systemd also gives up if
/// the library says that one may try again.
fn kind(r: c_int) -> &'static str {
    match r {
        OK => "good",
        EOF => "end",
        WARN => "warning",
        _ => "error",
    }
}

/// The library refuses this with the formats that the test has chosen. Asked for those of systemd it has to say the same as ours.
fn compare_refusals(plain: &OwnedFd) {
    let data = contents(plain.as_raw_fd());
    let c = c();
    // SAFETY: an archive of our own.
    let theirs = unsafe {
        let a = (c.archive_read_new)();
        (c.archive_read_support_format_tar)(a);
        (c.archive_read_support_format_cpio)(a);
        let mut entry = null_mut();
        let mut r = (c.archive_read_open_memory)(a, data.as_ptr(), data.len());
        if r == OK {
            r = (c.archive_read_next_header)(a, &mut entry);
        }
        let error = (!matches!(r, OK | WARN | EOF)).then(|| message(a));
        (c.archive_read_free)(a);
        error
    };
    // SAFETY: the file is closed after the reader is gone.
    let ours = Reader::new(unsafe { borrow(plain) }).and_then(|mut reader| reader.next_entry());
    compare("refusal", ours.err().map(|e| e.0), theirs);
    trace("refuse");
}

fn header(a: P, r: c_int, e: P) -> c_int {
    let Some(mut reading) = state(|s| s.reading.remove(&a.addr())) else {
        return r;
    };
    let mut error = None;
    if std::mem::take(&mut reading.is_first) {
        // SAFETY: an archive of the library.
        let format = unsafe { (c().archive_format)(a) } & FORMAT_MASK;
        if !matches!(format, TAR | CPIO) {
            return r;
        }
        trace("read");
        // SAFETY: the file is closed after the reader is gone.
        match Reader::new(unsafe { borrow(&reading.plain) }) {
            Ok(reader) => reading.reader = Some(reader),
            Err(e) => error = Some(e),
        }
    }
    let next = match (error, &mut reading.reader) {
        (Some(e), _) => Err(e),
        (None, Some(reader)) => reader.next_entry(),
        (None, None) => return r,
    };
    let (result, text) = match &next {
        Ok(None) => (EOF, None),
        Ok(Some((_, None))) => (OK, None),
        Ok(Some((_, Some(warning)))) => (WARN, Some(warning.clone())),
        Err(e) => (FATAL, Some(e.0.clone())),
    };
    let error = (r != OK && r != EOF).then(|| message(a));
    compare(
        "header",
        (kind(result), text.map(comparable)),
        (kind(r), error.map(comparable)),
    );
    if let Ok(Some((entry, _))) = next
        && matches!(r, OK | WARN)
    {
        // SAFETY: the entry of the library, of which the test has not seen anything yet.
        compare_fields(ours(&entry), unsafe { theirs(e) });
        reading.contents = None;
        state(|s| s.reading.insert(a.addr(), reading));
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_read_next_header(a: P, entry: *mut P) -> c_int {
    // SAFETY: up to the caller.
    unsafe {
        let r = (c().archive_read_next_header)(a, entry);
        header(a, r, *entry)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_read_next_header2(a: P, entry: P) -> c_int {
    forget_entry(entry);
    // SAFETY: up to the caller.
    header(
        a,
        unsafe { (c().archive_read_next_header2)(a, entry) },
        entry,
    )
}

/// Lets `f` compare with what ours reads. It says whether it goes on.
fn with_contents(a: P, f: impl FnOnce(&mut Contents, &mut Reader<'static>) -> bool) {
    state(|s| {
        let reading = s.reading.get_mut(&a.addr());
        if let Some(Reading {
            reader: Some(reader),
            contents,
            ..
        }) = reading
            && !f(contents.get_or_insert_default(), reader)
        {
            s.reading.remove(&a.addr());
        }
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_read_data(a: P, buffer: *mut u8, len: usize) -> isize {
    // SAFETY: up to the caller.
    let r = unsafe { (c().archive_read_data)(a, buffer, len) };
    with_contents(a, |contents, reader| {
        let Ok(n) = usize::try_from(r) else {
            contents.compare_error(reader, message(a));
            return false;
        };
        let end = contents.position + n as i64;
        contents.advance(reader, (n == len).then_some(end));
        // SAFETY: so many were written.
        contents.compare("data", contents.position, unsafe { slice(buffer, n) });
        contents.position = end;
        if n < len {
            let ours = contents.end.clone().unwrap().map(|ours| ours.max(end));
            compare("end of data", ours, Ok(end));
        }
        true
    });
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_read_data_block(
    a: P,
    buffer: *mut *const u8,
    len: *mut usize,
    offset: *mut i64,
) -> c_int {
    // SAFETY: up to the caller.
    let r = unsafe { (c().archive_read_data_block)(a, buffer, len, offset) };
    with_contents(a, |contents, reader| {
        if !matches!(r, OK | EOF) {
            contents.compare_error(reader, message(a));
            return false;
        }
        // SAFETY: these are what the function says.
        let (data, offset) = unsafe { (if r == OK { slice(*buffer, *len) } else { &[] }, *offset) };
        let end = offset + data.len() as i64;
        contents.advance(reader, (r == OK).then_some(end));
        if contents.has_data(contents.position, offset) {
            let ours: Vec<_> = contents.pieces.iter().map(|p| (p.0, p.1.len())).collect();
            difference("hole", ours, (contents.position, offset));
        }
        contents.compare("block", offset, data);
        contents.position = end;
        if r == EOF {
            compare("end of blocks", contents.end.clone().unwrap(), Ok(offset));
        }
        true
    });
    r
}

/// This is what systemd calls. The test gets what ours writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_read_data_into_fd(a: P, fd: c_int) -> c_int {
    let reading = state(|s| s.reading.remove(&a.addr()));
    let Some((mut reading, mut reader)) = reading.and_then(|mut r| {
        let reader = r.reader.take()?;
        Some((r, reader))
    }) else {
        // SAFETY: up to the caller.
        return unsafe { (c().archive_read_data_into_fd)(a, fd) };
    };
    assert!(
        reading.contents.is_none(),
        "nobody reads the contents twice"
    );
    let theirs = memfd(&[]);
    // SAFETY: up to the caller, and a file of our own.
    let (r, start) = unsafe {
        (
            (c().archive_read_data_into_fd)(a, theirs.as_raw_fd()),
            libc::lseek(fd, 0, libc::SEEK_CUR),
        )
    };
    // SAFETY: the test does not close it meanwhile.
    let ours = reader.read_data_into_fd(unsafe { BorrowedFd::borrow_raw(fd) });
    compare(
        "data into fd",
        ours.map_err(|e| e.0),
        if r == OK { Ok(()) } else { Err(message(a)) },
    );
    if let Ok(start) = usize::try_from(start) {
        let ours = contents(fd).split_off(start);
        if ours != contents(theirs.as_raw_fd()) {
            difference("contents", ours.len(), contents(theirs.as_raw_fd()).len());
        }
    }
    reading.reader = Some(reader);
    if r == OK {
        state(|s| s.reading.insert(a.addr(), reading));
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_read_close(a: P) -> c_int {
    forget(a);
    // SAFETY: up to the caller.
    unsafe { (c().archive_read_close)(a) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_read_free(a: P) -> c_int {
    forget(a);
    // SAFETY: up to the caller.
    unsafe { (c().archive_read_free)(a) }
}

/// With any of these it is something that systemd never asks for.
macro_rules! options {
    ($($name:ident($($arg:ident: $type:ty),*);)+) => { $(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(a: P, $($arg: $type),*) -> c_int {
            let original: unsafe extern "C" fn(P, $($type),*) -> c_int =
                original(CStr::from_bytes_with_nul(concat!(stringify!($name), "\0").as_bytes()).unwrap());
            state(|s| {
                s.with_options.insert(a.addr());
                s.reading.remove(&a.addr());
                s.writing.remove(&a.addr());
            });
            // SAFETY: up to the caller.
            unsafe { original(a, $($arg),*) }
        }
    )+ };
}

options! {
    archive_read_set_format(format: c_int);
    archive_read_append_filter(filter: c_int);
    archive_read_set_format_option(module: Str, option: Str, value: Str);
    archive_read_set_filter_option(module: Str, option: Str, value: Str);
    archive_read_set_option(module: Str, option: Str, value: Str);
    archive_read_set_options(options: Str);
    archive_write_set_format_option(module: Str, option: Str, value: Str);
    archive_write_set_option(module: Str, option: Str, value: Str);
    archive_write_set_options(options: Str);
    archive_write_zip_set_compression_deflate();
    archive_write_zip_set_compression_store();
    archive_write_zip_set_compression_lzma();
    archive_write_zip_set_compression_xz();
    archive_write_zip_set_compression_bzip2();
    archive_write_zip_set_compression_zstd();
}

// Writing

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_new() -> P {
    // SAFETY: no arguments.
    forget(unsafe { (c().archive_write_new)() })
}

fn write_beside(a: P, result: c_int, target: impl FnOnce() -> Target) -> c_int {
    // SAFETY: an archive of the library.
    let (format, filter) = unsafe { ((c().archive_format)(a), (c().archive_filter_code)(a, 0)) };
    if result != OK || state(|s| s.with_options.contains(&a.addr())) {
        return result;
    }
    let name = match (format, filter) {
        (PAX, 0) => None,
        (PAX_RESTRICTED, 0) => Some("x.tar"),
        (PAX_RESTRICTED, 1) => Some("x.tar.gz"),
        (PAX_RESTRICTED, 2) => Some("x.tar.bz2"),
        (PAX_RESTRICTED, 6) => Some("x.tar.xz"),
        (PAX_RESTRICTED, 14) => Some("x.tar.zst"),
        (ZIP, 0) => Some("x.zip"),
        _ => return result,
    };
    let file = memfd(&[]);
    // SAFETY: the file is closed after the writer is gone.
    let writer = ArchiveFormat::new(name)
        .and_then(|f| f.open(unsafe { borrow(&file) }))
        .unwrap();
    let writing = Writing {
        writer,
        file,
        target: target(),
        is_compressed: filter != 0,
        is_zip: format == ZIP,
        others: Vec::new(),
        is_over: false,
    };
    state(|s| s.writing.insert(a.addr(), writing));
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_open_memory(
    a: P,
    buffer: *mut u8,
    len: usize,
    used: *mut usize,
) -> c_int {
    // SAFETY: up to the caller.
    let r = unsafe { (c().archive_write_open_memory)(a, buffer, len, used) };
    write_beside(a, r, || Target::Memory(buffer, used))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_open_filename(a: P, name: Str) -> c_int {
    // SAFETY: up to the caller.
    let (r, name) = unsafe { ((c().archive_write_open_filename)(a, name), bytes(name)) };
    match name {
        Some(name) => write_beside(a, r, || Target::File(OsStr::from_bytes(&name).into())),
        None => r,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_open_fd(a: P, fd: c_int) -> c_int {
    // SAFETY: up to the caller.
    let r = unsafe { (c().archive_write_open_fd)(a, fd) };
    write_beside(a, r, || Target::Fd(fd))
}

/// What ours has of an entry of the library, and what the entry has beyond that.
unsafe fn convert(e: P, others: &mut Vec<&'static str>) -> Entry {
    let c = c();
    // SAFETY: an entry of the library.
    unsafe {
        let theirs = theirs(e);
        let mut entry = Entry::new();
        entry.pathname = theirs.pathname.map(|s| s.0);
        if let Some(size) = theirs.size {
            entry.set_size(size);
        }
        if (c.archive_entry_filetype_is_set)(e) != 0 {
            entry.set_filetype(theirs.mode);
        }
        if (c.archive_entry_perm_is_set)(e) != 0 {
            entry.set_perm(theirs.mode);
        }
        if let Some(target) = &theirs.hardlink {
            entry.set_hardlink(&target.0);
        } else if let Some(target) = &theirs.symlink {
            entry.set_symlink(&target.0);
        }
        (entry.uid, entry.gid, entry.mtime, entry.fflags) =
            (theirs.uid, theirs.gid, theirs.mtime, theirs.fflags);
        if (c.archive_entry_ctime_is_set)(e) != 0 {
            entry.ctime = Some((
                (c.archive_entry_ctime)(e),
                (c.archive_entry_ctime_nsec)(e) as u32,
            ));
        }
        entry.rdev = (theirs.rdev != (0, 0)).then_some(theirs.rdev);
        for (name, value) in theirs.xattrs.iter().rev() {
            entry.add_xattr(&name.0, &value.0);
        }
        for (type_, ours) in ACL_TYPES {
            for (tag, permset, id, name) in acl_entries(e, type_).unwrap_or_default() {
                let tag = TAGS.iter().find(|t| t.0 == tag).unwrap().1;
                if name.is_some_and(|n| !n.is_empty()) {
                    others.push("names in ACLs");
                }
                assert!(entry.add_acl(
                    ours,
                    AclEntry {
                        tag,
                        permset: permset as u8,
                        id
                    }
                ));
            }
        }
        (c.archive_entry_sparse_reset)(e);
        let (mut offset, mut length) = (0, 0);
        while (c.archive_entry_sparse_next)(e, &mut offset, &mut length) == OK {
            entry.add_sparse(offset, length);
        }
        let mut n = 0;
        let is_name = |s| bytes(s).is_some_and(|s| !s.is_empty());
        for (what, is_there) in [
            (
                "names of the owner",
                is_name((c.archive_entry_uname)(e)) || is_name((c.archive_entry_gname)(e)),
            ),
            ("atime", (c.archive_entry_atime_is_set)(e) != 0),
            ("birthtime", (c.archive_entry_birthtime_is_set)(e) != 0),
            (
                "device, inode or number of links",
                (c.archive_entry_dev)(e) != 0
                    || (c.archive_entry_ino)(e) != 0
                    || (c.archive_entry_nlink)(e) != 0,
            ),
            (
                "metadata of macOS",
                !(c.archive_entry_mac_metadata)(e, &mut n).is_null(),
            ),
            (
                "ACLs of NFSv4",
                (c.archive_entry_acl_types)(e) & !0x300 != 0,
            ),
        ] {
            if is_there {
                others.push(what);
            }
        }
        entry
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_header(a: P, entry: P) -> c_int {
    state(|s| {
        let Some(w) = s.writing.get_mut(&a.addr()) else {
            // SAFETY: up to the caller.
            return unsafe { (c().archive_write_header)(a, entry) };
        };
        // SAFETY: up to the caller. The library may change the entry, so ours is made before that.
        let (ours, r) = unsafe {
            let ours = convert(entry, &mut w.others);
            (ours, (c().archive_write_header)(a, entry))
        };
        if !w.is_over {
            let ours = w.writer.write_header(&ours).map_err(|e| e.0);
            let theirs = if r < WARN { Err(message(a)) } else { Ok(()) };
            // Whoever gets an error here gives up, so what a second one does is not the question.
            w.is_over = ours.is_err() || theirs.is_err();
            if w.others.is_empty() {
                compare("writing a header", ours, theirs);
            }
        }
        r
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_data(a: P, data: *const u8, len: usize) -> isize {
    // SAFETY: up to the caller.
    let r = unsafe { (c().archive_write_data)(a, data, len) };
    state(|s| {
        if let Some(w) = s.writing.get_mut(&a.addr())
            && !w.is_over
        {
            // SAFETY: up to the caller.
            let ours = w
                .writer
                .write_data(unsafe { slice(data, len) })
                .map_err(|e| e.0);
            let theirs = if r < 0 { Err(message(a)) } else { Ok(()) };
            w.is_over = ours.is_err() || theirs.is_err();
            compare("writing data", ours, theirs);
        }
    });
    r
}

/// Names, modes and contents of a ZIP archive, as the library reads them
fn unzip(data: &[u8]) -> Vec<(Fields, Vec<u8>)> {
    let c = c();
    let mut l = Vec::new();
    // SAFETY: an archive of our own, and buffers with their sizes.
    unsafe {
        let a = (c.archive_read_new)();
        (c.archive_read_support_format_zip)(a);
        assert_eq!(
            (c.archive_read_open_memory)(a, data.as_ptr(), data.len()),
            OK
        );
        let mut entry = null_mut();
        while (c.archive_read_next_header)(a, &mut entry) == OK {
            let mut contents = Vec::new();
            let mut buffer = vec![0; 1 << 20];
            while let Ok(n @ 1..) =
                usize::try_from((c.archive_read_data)(a, buffer.as_mut_ptr(), buffer.len()))
            {
                contents.extend_from_slice(&buffer[..n]);
            }
            l.push((theirs(entry), contents));
        }
        (c.archive_read_free)(a);
    }
    l
}

/// Compares the archives. `r` is what the library has said about the end.
fn finish(mut w: Writing, r: c_int, error: String) {
    if w.is_over {
        trace("write, with an error");
        return;
    }
    let result = w.writer.finish().map_err(|e| e.0);
    compare(
        "end of the archive",
        result,
        if r < WARN { Err(error) } else { Ok(()) },
    );
    let mut ours = contents(w.file.as_raw_fd());
    let mut theirs = match &w.target {
        // SAFETY: the test still has both.
        Target::Memory(data, used) => unsafe { slice(*data, **used) }.to_vec(),
        Target::File(path) => std::fs::read(path).unwrap(),
        Target::Fd(fd) => contents(*fd),
    };
    if w.is_compressed {
        (ours, theirs) = (unpack(&ours).unwrap(), unpack(&theirs).unwrap());
    }
    // The test may ask for blocks, which ours only has for tapes and pipes.
    if theirs.len() > ours.len() && theirs[ours.len()..].iter().all(|b| *b == 0) {
        ours.resize(theirs.len(), 0);
    }
    if ours == theirs {
        trace("write");
    } else if w.is_zip && unzip(&ours) == unzip(&theirs) {
        // Another compressor than zlib.
        trace("write, the same in other bytes");
    } else if w.others.is_empty() {
        let at = ours.iter().zip(&theirs).position(|(a, b)| a != b);
        difference("archive", (ours.len(), at), theirs.len());
    } else {
        w.others.sort_unstable();
        w.others.dedup();
        trace(&format!("not ours: {}", w.others.join(", ")));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_close(a: P) -> c_int {
    let w = state(|s| s.writing.remove(&a.addr()));
    // SAFETY: up to the caller.
    let r = unsafe { (c().archive_write_close)(a) };
    if let Some(w) = w {
        finish(w, r, message(a));
    }
    r
}

/// It also closes the archive if that has not happened yet. The library only does that if there was no error before.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_free(a: P) -> c_int {
    let is_open = state(|s| s.writing.get(&a.addr()).is_some_and(|w| !w.is_over));
    // SAFETY: up to the caller.
    unsafe {
        let r = if is_open { archive_write_close(a) } else { OK };
        state(|s| s.writing.remove(&a.addr()));
        (c().archive_write_free)(a).min(r)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_write_fail(a: P) -> c_int {
    state(|s| s.writing.remove(&a.addr()));
    let original: unsafe extern "C" fn(P) -> c_int = original(c"archive_write_fail");
    // SAFETY: up to the caller.
    unsafe { original(a) }
}

// ACLs of an entry

fn forget_entry(e: P) {
    state(|s| s.entries.remove(&e.addr()));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_entry_new() -> P {
    // SAFETY: no arguments.
    let e = unsafe { (c().archive_entry_new)() };
    state(|s| s.entries.insert(e.addr(), WithAcl::default()));
    e
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_entry_free(e: P) {
    forget_entry(e);
    // SAFETY: up to the caller.
    unsafe { (c().archive_entry_free)(e) };
}

/// Lets `f` do the same with ours. It says whether it is something that ours has. Both have to come to the same mode.
unsafe fn with_acl(
    e: P,
    type_: c_int,
    f: impl FnOnce(&mut WithAcl, AclType) -> bool,
    original: impl FnOnce() -> c_int,
) -> c_int {
    // SAFETY: up to the caller.
    let mode = || unsafe { (c().archive_entry_mode)(e) };
    let ours = state(|s| s.entries.remove(&e.addr())).zip(ACL_TYPES.iter().find(|t| t.0 == type_));
    let before = mode();
    let r = original();
    if let Some((mut acl, (_, type_))) = ours {
        acl.entry.mode = before;
        if f(&mut acl, *type_) {
            compare("mode with an ACL", acl.entry.mode, mode());
            state(|s| s.entries.insert(e.addr(), acl));
        }
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_entry_acl_clear(e: P) {
    state(|s| {
        if let Some(acl) = s.entries.get_mut(&e.addr()) {
            *acl = WithAcl::default();
        }
    });
    // SAFETY: up to the caller.
    unsafe { (c().archive_entry_acl_clear)(e) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_entry_acl_add_entry(
    e: P,
    type_: c_int,
    permset: c_int,
    tag: c_int,
    id: c_int,
    name: Str,
) -> c_int {
    let result = std::cell::Cell::new(OK);
    let ours = |acl: &mut WithAcl, type_| {
        let tag = TAGS.iter().find(|t| t.0 == tag);
        let (Some((_, tag)), Ok(permset @ 0..=7)) = (tag, u8::try_from(permset)) else {
            // Neither of them knows such an entry.
            compare("adding to an ACL", false, result.get() == OK);
            return true;
        };
        let tag = *tag;
        let ours = acl.entry.add_acl(type_, AclEntry { tag, permset, id });
        compare("adding to an ACL", ours, result.get() == OK);
        true
    };
    // SAFETY: up to the caller.
    unsafe {
        with_acl(e, type_, ours, || {
            result.set((c().archive_entry_acl_add_entry)(
                e, type_, permset, tag, id, name,
            ));
            result.get()
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_entry_acl_from_text(e: P, text: Str, type_: c_int) -> c_int {
    let result = std::cell::Cell::new(OK);
    // SAFETY: up to the caller.
    unsafe {
        let copy = bytes(text).unwrap_or_default();
        let ours = |acl: &mut WithAcl, type_| {
            let ours = match for_tests::parse_acl(&mut acl.entry, &copy, type_) {
                Some(true) => OK,
                Some(false) => WARN,
                None => FATAL,
            };
            compare("ACL from a text", kind(ours), kind(result.get()));
            true
        };
        with_acl(e, type_, ours, || {
            result.set((c().archive_entry_acl_from_text)(e, text, type_));
            result.get()
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_entry_acl_reset(e: P, type_: c_int) -> c_int {
    // SAFETY: up to the caller.
    let r = unsafe { (c().archive_entry_acl_reset)(e, type_) };
    state(|s| {
        let ours = s.entries.get_mut(&e.addr());
        if let Some((acl, (_, our_type))) = ours.zip(ACL_TYPES.iter().find(|t| t.0 == type_)) {
            // SAFETY: up to the caller.
            acl.entry.mode = unsafe { (c().archive_entry_mode)(e) };
            let entries = our_acl(&acl.entry, *our_type).unwrap_or_default();
            compare("entries of an ACL", entries.len(), r as usize);
            trace("ACL");
            acl.rest = Some((type_, entries));
        }
    });
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn archive_entry_acl_next(
    e: P,
    want: c_int,
    type_: *mut c_int,
    permset: *mut c_int,
    tag: *mut c_int,
    id: *mut c_int,
    name: *mut Str,
) -> c_int {
    // SAFETY: up to the caller.
    let r = unsafe { (c().archive_entry_acl_next)(e, want, type_, permset, tag, id, name) };
    state(|s| {
        if let Some(WithAcl {
            rest: Some((our_type, rest)),
            ..
        }) = s.entries.get_mut(&e.addr())
            && *our_type == want
        {
            let ours = (!rest.is_empty()).then(|| rest.remove(0));
            // SAFETY: up to the caller.
            let theirs = (r == OK).then(|| unsafe { (*tag, *permset, *id) });
            compare("entry of an ACL", ours, theirs);
        }
    });
    r
}

/// Ours has nothing like these, or cannot tell what they do.
macro_rules! other_acls {
    ($($name:ident($($arg:ident: $type:ty),*);)+) => { $(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(e: P, $($arg: $type),*) -> c_int {
            forget_entry(e);
            let original: unsafe extern "C" fn(P, $($type),*) -> c_int =
                original(CStr::from_bytes_with_nul(concat!(stringify!($name), "\0").as_bytes()).unwrap());
            // SAFETY: up to the caller.
            unsafe { original(e, $($arg),*) }
        }
    )+ };
}

other_acls! {
    archive_entry_acl_add_entry_w(type_: c_int, permset: c_int, tag: c_int, id: c_int, name: *const c_int);
    archive_entry_acl_from_text_w(text: *const c_int, type_: c_int);
}
