//! `sd-journal.h`

mod send;

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::ptr;
use std::slice;
use std::sync::Arc;

// The struct below has the name of the crate.
use ::sd_journal::Data;
use ::sd_journal::sd_journal::{self as journal, Journal, JournalFlags, journal_origin_changed};
use sd_basic::id128::sd_id128_get_boot;
use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result};

use crate::ffi::{IntoC, assert_return, neg, path_text, put, strdup, text};
use crate::sd_id128::sd_id128_t;

pub use send::*;

const SD_JOURNAL_TAKE_DIRECTORY_FD: c_int = 1 << 7;

/// A [`Journal`], and what C code has pointers to.
///
/// The interface only promises that data is there until the next call that reads some. In C it often stays longer, and programs that
/// look at two fields at a time work because of that: what is not compressed is there as long as its part of the file is mapped, for
/// which the journal has the same cache as in C, and what is compressed until something else of the same file is decompressed.
pub struct sd_journal {
    journal: Journal,
    data: Option<Data>,
    unique: Option<Data>,
    /// By the path of the file.
    decompressed: HashMap<String, Vec<u8>>,
    field: CString,
    /// The descriptor of the directory, if the caller did not give it away.
    borrowed: Option<Arc<OwnedFd>>,
}

/// The journal, unless there is none or this is a child of the process that opened it.
macro_rules! journal {
    ($j:ident) => {{
        assert_return!(!$j.is_null(), neg(Errno::EINVAL));
        // SAFETY: a journal, which only one thread at a time may use.
        let j = unsafe { &mut *$j };
        assert_return!(!journal_origin_changed(&j.journal), neg(Errno::ECHILD));
        j
    }};
}

/// Leaves the descriptor open, unless somebody else has a reference to it.
fn give_back(fd: Arc<OwnedFd>) {
    if let Some(fd) = Arc::into_inner(fd) {
        let _ = fd.into_raw_fd();
    }
}

/// # Safety
///
/// `ret` is valid for writes.
unsafe fn put_new(ret: *mut *mut sd_journal, j: Result<Journal>) -> c_int {
    j.map(|journal| {
        let new = Box::new(sd_journal {
            journal,
            data: None,
            unique: None,
            decompressed: HashMap::new(),
            field: CString::default(),
            borrowed: None,
        });
        // SAFETY: see above.
        unsafe { ret.write(Box::into_raw(new)) };
    })
    .into_c()
}

fn flags(flags: c_int) -> JournalFlags {
    JournalFlags::from_bits_retain(flags.cast_unsigned())
}

// Opening

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_open(ret: *mut *mut sd_journal, flags: c_int) -> c_int {
    // SAFETY: the same arguments.
    unsafe { sd_journal_open_namespace(ret, ptr::null(), flags) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_open_namespace(
    ret: *mut *mut sd_journal,
    name_space: *const c_char,
    flags_: c_int,
) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: a C string or NULL, and a place for the result.
    unsafe {
        let namespace = (!name_space.is_null()).then(|| text(name_space));
        put_new(
            ret,
            journal::sd_journal_open_namespace(namespace.as_deref(), flags(flags_)),
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_open_container(
    ret: *mut *mut sd_journal,
    machine: *const c_char,
    flags_: c_int,
) -> c_int {
    assert_return!(!machine.is_null(), neg(Errno::EINVAL));
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: a C string, and a place for the result.
    unsafe {
        put_new(
            ret,
            journal::sd_journal_open_container(&text(machine), flags(flags_)),
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_open_directory(
    ret: *mut *mut sd_journal,
    path: *const c_char,
    flags_: c_int,
) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_return!(!path.is_null(), neg(Errno::EINVAL));
    // SAFETY: a C string, and a place for the result.
    unsafe {
        put_new(
            ret,
            journal::sd_journal_open_directory(&path_text(path), flags(flags_)),
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_open_files(
    ret: *mut *mut sd_journal,
    paths: *mut *const c_char,
    flags_: c_int,
) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: NULL, or a list of C strings that ends with NULL, and a place for the result.
    unsafe {
        let mut l = Vec::new();
        let mut p = paths;
        while !p.is_null() && !(*p).is_null() {
            l.push(path_text(*p));
            p = p.add(1);
        }
        put_new(ret, journal::sd_journal_open_files(&l, flags(flags_)))
    }
}

/// The descriptor belongs to the caller if this fails, and else as well without a flag that gives it away.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_open_directory_fd(
    ret: *mut *mut sd_journal,
    fd: c_int,
    flags_: c_int,
) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_return!(fd >= 0, neg(Errno::EBADF));
    // SAFETY: whoever drops it last gives it back if it is not ours.
    let fd = Arc::new(unsafe { OwnedFd::from_raw_fd(fd) });
    let j =
        journal::journal_open_directory_shared(&fd, flags(flags_ & !SD_JOURNAL_TAKE_DIRECTORY_FD));
    let take = j.is_ok() && flags_ & SD_JOURNAL_TAKE_DIRECTORY_FD != 0;
    // SAFETY: a place for the result, which is a journal if this succeeds.
    unsafe {
        let r = put_new(ret, j);
        if r < 0 {
            give_back(fd);
        } else if !take {
            (**ret).borrowed = Some(fd);
        }
        r
    }
}

/// The descriptors belong to the journal if this succeeds, and all of them to the caller if not.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_open_files_fd(
    ret: *mut *mut sd_journal,
    fds: *mut c_int,
    n_fds: c_uint,
    flags_: c_int,
) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    assert_return!(n_fds > 0, neg(Errno::EBADF));
    // SAFETY: as many descriptors as the caller says, and a place for the result. The descriptors are given back on failure.
    unsafe {
        let numbers = slice::from_raw_parts(fds, n_fds as usize);
        let good: Vec<_> = numbers
            .iter()
            .take_while(|fd| **fd >= 0)
            .map(|fd| Arc::new(OwnedFd::from_raw_fd(*fd)))
            .collect();
        let j = if good.is_empty() {
            // The flags come before the first look at a descriptor.
            journal::sd_journal_open_files(&[""; 0], flags(flags_)).and(Err(Errno::EBADF))
        } else {
            journal::journal_open_files_shared(&good, flags(flags_)).and_then(|j| {
                if good.len() == numbers.len() {
                    Ok(j)
                } else {
                    Err(Errno::EBADF)
                }
            })
        };
        if j.is_err() {
            good.into_iter().for_each(give_back);
        }
        put_new(ret, j)
    }
}

/// Does nothing in a child after fork(), as in C.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_close(j: *mut sd_journal) {
    // SAFETY: a journal or NULL, made with Box::into_raw().
    unsafe {
        if j.is_null() || journal_origin_changed(&(*j).journal) {
            return;
        }
        let mut j = Box::from_raw(j);
        let borrowed = j.borrowed.take();
        drop(j);
        borrowed.into_iter().for_each(give_back);
    }
}

// Moving

macro_rules! steps {
    ($($name:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(j: *mut sd_journal) -> c_int {
            journal::$name(&mut journal!(j).journal).into_c()
        }
    )*};
}

steps! {
    sd_journal_next;
    sd_journal_previous;
    sd_journal_add_conjunction;
    sd_journal_add_disjunction;
    sd_journal_seek_head;
    sd_journal_seek_tail;
    sd_journal_get_events;
    sd_journal_reliable_fd;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_step_one(j: *mut sd_journal, advanced: c_int) -> c_int {
    journal::sd_journal_step_one(&mut journal!(j).journal, advanced != 0).into_c()
}

/// At most `INT_MAX`, the largest number that is not refused.
fn steps(n: Result<u64>) -> c_int {
    n.map(|n| n as c_int).into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_next_skip(j: *mut sd_journal, skip: u64) -> c_int {
    steps(journal::sd_journal_next_skip(
        &mut journal!(j).journal,
        skip,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_previous_skip(j: *mut sd_journal, skip: u64) -> c_int {
    steps(journal::sd_journal_previous_skip(
        &mut journal!(j).journal,
        skip,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_seek_monotonic_usec(
    j: *mut sd_journal,
    boot_id: sd_id128_t,
    usec: u64,
) -> c_int {
    journal::sd_journal_seek_monotonic_usec(&mut journal!(j).journal, boot_id.into(), usec).into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_seek_realtime_usec(j: *mut sd_journal, usec: u64) -> c_int {
    journal::sd_journal_seek_realtime_usec(&mut journal!(j).journal, usec).into_c()
}

/// A cursor is ASCII. Whatever is not becomes another character that means nothing, and stays a single one: C ignores unknown keys.
///
/// # Safety
///
/// `cursor` is a C string.
unsafe fn cursor_text(cursor: *const c_char) -> String {
    // SAFETY: see above.
    let cursor = unsafe { CStr::from_ptr(cursor) }.to_bytes();
    cursor
        .iter()
        .map(|b| if b.is_ascii() { char::from(*b) } else { '?' })
        .collect()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_seek_cursor(
    j: *mut sd_journal,
    cursor: *const c_char,
) -> c_int {
    let j = journal!(j);
    assert_return!(!cursor.is_null(), neg(Errno::EINVAL));
    // SAFETY: a C string.
    journal::sd_journal_seek_cursor(&mut j.journal, &unsafe { cursor_text(cursor) }).into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_test_cursor(
    j: *mut sd_journal,
    cursor: *const c_char,
) -> c_int {
    let j = journal!(j);
    assert_return!(!cursor.is_null(), neg(Errno::EINVAL));
    // SAFETY: a C string.
    journal::sd_journal_test_cursor(&mut j.journal, &unsafe { cursor_text(cursor) }).into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_get_cursor(j: *mut sd_journal, ret: *mut *mut c_char) -> c_int {
    journal::sd_journal_get_cursor(&mut journal!(j).journal)
        .and_then(|cursor| {
            if !ret.is_null() {
                // SAFETY: a place for the result.
                unsafe { ret.write(strdup(cursor)?) };
            }
            Ok(())
        })
        .into_c()
}

// Matches

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_add_match(
    j: *mut sd_journal,
    data: *const c_void,
    size: usize,
) -> c_int {
    let j = journal!(j);
    assert_return!(!data.is_null(), neg(Errno::EINVAL));
    // SAFETY: as long as the caller says, or a C string if that is one of the two that stand for one.
    let data = unsafe {
        if matches!(size, 0 | usize::MAX) {
            CStr::from_ptr(data.cast()).to_bytes()
        } else {
            slice::from_raw_parts(data.cast(), size)
        }
    };
    journal::sd_journal_add_match(&mut j.journal, data).into_c()
}

/// These do nothing in a child after fork() or without a journal.
macro_rules! resets {
    ($($name:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(j: *mut sd_journal) {
            if !j.is_null() {
                // SAFETY: a journal.
                journal::$name(unsafe { &mut (*j).journal });
            }
        }
    )*};
}

resets! {
    sd_journal_flush_matches;
    sd_journal_restart_data;
    sd_journal_restart_unique;
    sd_journal_restart_fields;
}

// The current entry

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_get_realtime_usec(j: *mut sd_journal, ret: *mut u64) -> c_int {
    journal::sd_journal_get_realtime_usec(&mut journal!(j).journal)
        // SAFETY: a place for the result or NULL.
        .map(|t| unsafe { put(ret, t) })
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_get_monotonic_usec(
    j: *mut sd_journal,
    ret_monotonic: *mut u64,
    ret_boot_id: *mut sd_id128_t,
) -> c_int {
    let j = journal!(j);
    (|| {
        // Whoever does not ask which boot it is means this one.
        if ret_boot_id.is_null() {
            let boot_id = journal::journal_get_entry_boot_id(&mut j.journal)?;
            if sd_id128_get_boot()? != boot_id {
                return Err(Errno::ESTALE);
            }
        }
        let (t, boot_id) = journal::sd_journal_get_monotonic_usec(&mut j.journal)?;
        // SAFETY: places for the results or NULL.
        unsafe {
            put(ret_monotonic, t);
            put(ret_boot_id, boot_id.into());
        }
        Ok(())
    })()
    .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_get_seqnum(
    j: *mut sd_journal,
    ret_seqnum: *mut u64,
    ret_seqnum_id: *mut sd_id128_t,
) -> c_int {
    journal::sd_journal_get_seqnum(&mut journal!(j).journal)
        // SAFETY: places for the results or NULL.
        .map(|(seqnum, id)| unsafe {
            put(ret_seqnum_id, id.into());
            put(ret_seqnum, seqnum);
        })
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_set_data_threshold(j: *mut sd_journal, sz: usize) -> c_int {
    journal::sd_journal_set_data_threshold(&mut journal!(j).journal, sz);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_get_data_threshold(
    j: *mut sd_journal,
    sz: *mut usize,
) -> c_int {
    let j = journal!(j);
    assert_return!(!sz.is_null(), neg(Errno::EINVAL));
    // SAFETY: a place for the result.
    unsafe { sz.write(journal::sd_journal_get_data_threshold(&j.journal)) };
    0
}

/// Keeps what C code gets a pointer to: in `slot` if it is a part of the file, and with the file if it is not.
fn keep<'a>(
    slot: &'a mut Option<Data>,
    decompressed: &'a mut HashMap<String, Vec<u8>>,
    path: Option<String>,
    data: Data,
) -> &'a [u8] {
    match data {
        Data::Owned(data) => decompressed
            .entry(path.unwrap_or_default())
            .insert_entry(data)
            .into_mut(),
        data @ Data::Mapped(_) => slot.insert(data),
    }
}

/// # Safety
///
/// Both are NULL or valid for writes.
unsafe fn put_data(ret_data: *mut *const c_void, ret_size: *mut usize, data: &[u8]) {
    // SAFETY: see above.
    unsafe {
        put(ret_data, data.as_ptr().cast());
        put(ret_size, data.len());
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_get_data(
    j: *mut sd_journal,
    field: *const c_char,
    ret_data: *mut *const c_void,
    ret_size: *mut usize,
) -> c_int {
    let j = journal!(j);
    assert_return!(!field.is_null(), neg(Errno::EINVAL));
    // SAFETY: a C string.
    let data = journal::sd_journal_get_data(&mut j.journal, &unsafe { text(field) });
    data.map(|data| {
        let path = j.journal.current_file().map(|f| f.path.clone());
        let data = keep(&mut j.data, &mut j.decompressed, path, data);
        // SAFETY: places for the results or NULL.
        unsafe { put_data(ret_data, ret_size, data) };
    })
    .into_c()
}

macro_rules! enumerations {
    ($($name:ident: $slot:ident, $file:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(
            j: *mut sd_journal,
            ret_data: *mut *const c_void,
            ret_size: *mut usize,
        ) -> c_int {
            let j = journal!(j);
            assert_return!(!ret_data.is_null(), neg(Errno::EINVAL));
            assert_return!(!ret_size.is_null(), neg(Errno::EINVAL));
            journal::$name(&mut j.journal)
                .map(|data| {
                    data.is_some_and(|data| {
                        let path = j.journal.$file().map(|f| f.path.clone());
                        let data = keep(&mut j.$slot, &mut j.decompressed, path, data);
                        // SAFETY: places for the results.
                        unsafe { put_data(ret_data, ret_size, data) };
                        true
                    })
                })
                .into_c()
        }
    )*};
}

enumerations! {
    sd_journal_enumerate_data: data, current_file;
    sd_journal_enumerate_available_data: data, current_file;
    sd_journal_enumerate_unique: unique, unique_file;
    sd_journal_enumerate_available_unique: unique, unique_file;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_query_unique(
    j: *mut sd_journal,
    field: *const c_char,
) -> c_int {
    let j = journal!(j);
    assert!(!field.is_null(), "the name of a field");
    // SAFETY: a C string.
    journal::sd_journal_query_unique(&mut j.journal, &unsafe { text(field) }).into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_enumerate_fields(
    j: *mut sd_journal,
    ret: *mut *const c_char,
) -> c_int {
    let j = journal!(j);
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // Without a file to begin with C leaves the caller's variable alone.
    let ended = !j.journal.files.is_empty() && !j.journal.fields_file_lost;
    journal::sd_journal_enumerate_fields(&mut j.journal)
        .map(|field| {
            let found = field.is_some();
            if let Some(field) = field {
                j.field = CString::new(field).unwrap_or_default();
            }
            // SAFETY: a place for the result.
            unsafe {
                if found {
                    ret.write(j.field.as_ptr());
                } else if ended {
                    ret.write(ptr::null());
                }
            }
            found
        })
        .into_c()
}

// Changes

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_get_fd(j: *mut sd_journal) -> c_int {
    journal::sd_journal_get_fd(&mut journal!(j).journal)
        .map(|fd| fd.as_raw_fd())
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_get_timeout(
    j: *mut sd_journal,
    timeout_usec: *mut u64,
) -> c_int {
    let j = journal!(j);
    assert_return!(
        !j.journal.flags.contains(JournalFlags::ASSUME_IMMUTABLE),
        neg(Errno::EUNATCH)
    );
    assert_return!(!timeout_usec.is_null(), neg(Errno::EINVAL));
    journal::sd_journal_get_timeout(&mut j.journal)
        .map(|t| {
            // SAFETY: a place for the result.
            unsafe { timeout_usec.write(t.unwrap_or(USEC_INFINITY)) };
            t.is_some()
        })
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_process(j: *mut sd_journal) -> c_int {
    journal::sd_journal_process(&mut journal!(j).journal)
        .map(|e| e as c_int)
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_wait(j: *mut sd_journal, timeout_usec: u64) -> c_int {
    journal::sd_journal_wait(&mut journal!(j).journal, timeout_usec)
        .map(|e| e as c_int)
        .into_c()
}

// The files

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_get_cutoff_realtime_usec(
    j: *mut sd_journal,
    from: *mut u64,
    to: *mut u64,
) -> c_int {
    let j = journal!(j);
    assert_return!(!from.is_null() || !to.is_null(), neg(Errno::EINVAL));
    assert_return!(from != to, neg(Errno::EINVAL));
    journal::sd_journal_get_cutoff_realtime_usec(&mut j.journal)
        .map(|cutoff| {
            let (f, t) = cutoff.unwrap_or_default();
            // SAFETY: places for the results or NULL.
            unsafe {
                put(from, f);
                put(to, t);
            }
            cutoff.is_some()
        })
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_get_cutoff_monotonic_usec(
    j: *mut sd_journal,
    boot_id: sd_id128_t,
    ret_from: *mut u64,
    ret_to: *mut u64,
) -> c_int {
    let j = journal!(j);
    assert_return!(ret_from != ret_to, neg(Errno::EINVAL));
    journal::sd_journal_get_cutoff_monotonic_usec(&mut j.journal, boot_id.into())
        .map(|cutoff| {
            let (f, t) = cutoff.unwrap_or((USEC_INFINITY, USEC_INFINITY));
            // SAFETY: places for the results or NULL.
            unsafe {
                put(ret_from, f);
                put(ret_to, t);
            }
            cutoff.is_some()
        })
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_get_usage(j: *mut sd_journal, ret_bytes: *mut u64) -> c_int {
    let j = journal!(j);
    assert_return!(!ret_bytes.is_null(), neg(Errno::EINVAL));
    journal::sd_journal_get_usage(&mut j.journal)
        // SAFETY: a place for the result.
        .map(|bytes| unsafe { ret_bytes.write(bytes) })
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_has_runtime_files(j: *mut sd_journal) -> c_int {
    assert_return!(!j.is_null(), neg(Errno::EINVAL));
    // SAFETY: a journal.
    journal::sd_journal_has_runtime_files(unsafe { &(*j).journal }).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_has_persistent_files(j: *mut sd_journal) -> c_int {
    assert_return!(!j.is_null(), neg(Errno::EINVAL));
    // SAFETY: a journal.
    journal::sd_journal_has_persistent_files(unsafe { &(*j).journal }).into()
}

// The catalog

/// # Safety
///
/// `ret` is valid for writes.
unsafe fn put_text(ret: *mut *mut c_char, text: Result<impl AsRef<[u8]>>) -> c_int {
    text.and_then(|text| {
        let text = text.as_ref();
        let end = text.iter().position(|b| *b == 0).unwrap_or(text.len());
        // SAFETY: see above.
        unsafe { ret.write(strdup(&text[..end])?) };
        Ok(())
    })
    .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_get_catalog(
    j: *mut sd_journal,
    ret: *mut *mut c_char,
) -> c_int {
    let j = journal!(j);
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: a place for the result.
    unsafe { put_text(ret, journal::sd_journal_get_catalog(&mut j.journal)) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_journal_get_catalog_for_message_id(
    id: sd_id128_t,
    ret: *mut *mut c_char,
) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: a place for the result.
    unsafe {
        put_text(
            ret,
            journal::sd_journal_get_catalog_for_message_id(id.into()),
        )
    }
}
