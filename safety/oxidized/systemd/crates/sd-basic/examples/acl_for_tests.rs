//! `libacl.so.1` over our lists, for the tests of acl, whose tools load it: see `tests/libacl.rs`. Never installed.
//!
//! What reads and writes the attributes of files is ours, and lists from a mode, masks and short texts. The functions
//! that change a list one entry at a time have no counterpart, so the entries are kept here. What systemd does not call
//! is done by the real library, `$LIBACL_ORIGINAL`.

#![allow(clippy::missing_safety_doc)]

use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::os::fd::{AsFd, BorrowedFd};
use std::ptr::null_mut;

use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::Mode;
use sd_basic::acl_util::{Acl, AclEntry, AclPerm, AclTag, AclType};
use sd_basic::dlsym_table;
use sd_basic::log::LOG_ERR;
use sd_basic::{Errno, Result};

const UNDEFINED_ID: u32 = u32::MAX;
const TYPE_ACCESS: c_uint = 0x8000;
const TYPE_DEFAULT: c_uint = 0x4000;
const TEXT_ABBREVIATE: c_int = 0x10;

dlsym_table! {
    struct Original({std::env::var("LIBACL_ORIGINAL").expect("$LIBACL_ORIGINAL is not set").leak()}, without note) {
        acl_check: fn(*mut c_void, *mut c_int) -> c_int,
        acl_cmp: fn(*mut c_void, *mut c_void) -> c_int,
        acl_create_entry: fn(*mut *mut c_void, *mut *mut c_void) -> c_int,
        acl_delete_def_file_at: fn(c_int, *const c_char, c_int) -> c_int,
        acl_equiv_mode: fn(*mut c_void, *mut libc::mode_t) -> c_int,
        acl_error: fn(c_int) -> *const c_char,
        acl_free: fn(*mut c_void) -> c_int,
        acl_add_perm: fn(*mut c_void, c_uint) -> c_int,
        acl_get_permset: fn(*mut c_void, *mut *mut c_void) -> c_int,
        acl_init: fn(c_int) -> *mut c_void,
        acl_set_qualifier: fn(*mut c_void, *const c_void) -> c_int,
        acl_set_tag_type: fn(*mut c_void, c_int) -> c_int,
        acl_to_any_text: fn(*mut c_void, *const c_char, c_char, c_int) -> *mut c_char,
    }
}

fn original() -> &'static Original {
    Original::get(LOG_ERR).unwrap()
}

pub struct Entry {
    tag: c_int,
    perm: u16,
    id: u32,
}

/// `acl_t`. The tools keep pointers to the entries.
#[derive(Default)]
pub struct List {
    entries: Vec<*mut Entry>,
    /// Which was the last one that somebody got, counted from 1
    current: usize,
}

thread_local! {
    /// `acl_free()` is for other things as well.
    static LISTS: RefCell<HashSet<*mut List>> = RefCell::default();
}

fn trace(what: &str) {
    if let Some(path) = std::env::var_os("ACL_FOR_TESTS_TRACE") {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        writeln!(f, "{what}").unwrap();
    }
}

fn fail<T>(e: Errno, value: T) -> T {
    Errno::set_raw(e as i32);
    value
}

impl List {
    fn new(acl: &Acl) -> *mut Self {
        let entry = |e: &AclEntry| {
            Box::into_raw(Box::new(Entry {
                tag: e.tag as c_int,
                perm: e.perm.bits(),
                id: e.id,
            }))
        };
        Self {
            entries: acl.entries.iter().map(entry).collect(),
            current: 0,
        }
        .register()
    }

    fn register(self) -> *mut Self {
        let p = Box::into_raw(Box::new(self));
        LISTS.with_borrow_mut(|l| l.insert(p));
        p
    }

    fn ours(&self) -> Result<Acl> {
        let entry = |e: &*mut Entry| {
            // SAFETY: one of ours, that was not deleted.
            let e = unsafe { &**e };
            let tag = [
                AclTag::UserObj,
                AclTag::User,
                AclTag::GroupObj,
                AclTag::Group,
                AclTag::Mask,
                AclTag::Other,
            ]
            .into_iter()
            .find(|t| *t as c_int == e.tag)
            .ok_or(Errno::EINVAL)?;
            Ok(AclEntry {
                tag,
                perm: AclPerm::from_bits_retain(e.perm),
                id: e.id,
            })
        };
        Ok(Acl {
            entries: self.entries.iter().map(entry).collect::<Result<_>>()?,
        })
    }

    /// The same list for the real library
    fn with_original<T>(&self, f: impl FnOnce(*mut c_void) -> T) -> T {
        let o = original();
        // SAFETY: as its manual pages say, and the list is freed after that.
        unsafe {
            let mut acl = (o.acl_init)(0);
            for e in &self.entries {
                let (mut entry, mut perms) = (null_mut(), null_mut());
                (o.acl_create_entry)(&raw mut acl, &raw mut entry);
                (o.acl_set_tag_type)(entry, (**e).tag);
                if [AclTag::User as c_int, AclTag::Group as c_int].contains(&(**e).tag) {
                    (o.acl_set_qualifier)(entry, (&raw const (**e).id).cast());
                }
                (o.acl_get_permset)(entry, &raw mut perms);
                (o.acl_add_perm)(perms, (**e).perm.into());
            }
            let r = f(acl);
            (o.acl_free)(acl);
            r
        }
    }

    /// `__acl_reorder_entry_obj_p()`: puts an entry in its place, unless it is not complete.
    fn reorder(&mut self, entry: *mut Entry) {
        // SAFETY: as above.
        let key = |e: *mut Entry| unsafe { ((*e).tag, (*e).id) };
        let (tag, id) = key(entry);
        let has_id = [AclTag::User as c_int, AclTag::Group as c_int].contains(&tag);
        if tag == 0 || (has_id && id == UNDEFINED_ID) {
            return;
        }
        let current = self.entries.get(self.current.wrapping_sub(1)).copied();
        self.entries.retain(|e| *e != entry);
        let at = self
            .entries
            .iter()
            .position(|e| key(*e) > (tag, id))
            .unwrap_or(self.entries.len());
        self.entries.insert(at, entry);
        if let Some(c) = current {
            self.current = 1 + self.entries.iter().position(|e| *e == c).unwrap();
        }
    }
}

/// The list that has the entry
fn list_of(entry: *mut Entry) -> *mut List {
    // SAFETY: only those that were not freed are there.
    let has = |l: &&*mut List| unsafe { (***l).entries.contains(&entry) };
    LISTS.with_borrow(|lists| *lists.iter().find(has).unwrap())
}

#[unsafe(no_mangle)]
pub extern "C" fn acl_init(_count: c_int) -> *mut List {
    List::default().register()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_dup(acl: *const List) -> *mut List {
    // SAFETY: a list.
    let copy = |e: &*mut Entry| unsafe {
        Box::into_raw(Box::new(Entry {
            ..std::ptr::read(*e)
        }))
    };
    // SAFETY: a list.
    List {
        entries: unsafe { &*acl }.entries.iter().map(copy).collect(),
        current: 0,
    }
    .register()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_free(p: *mut c_void) -> c_int {
    if LISTS.with_borrow_mut(|l| l.remove(&p.cast())) {
        // SAFETY: a list, once.
        let list = unsafe { Box::from_raw(p.cast::<List>()) };
        // SAFETY: nobody has them any more.
        list.entries
            .iter()
            .for_each(|e| unsafe { drop(Box::from_raw(*e)) });
    } else {
        // SAFETY: a string or an ID from malloc().
        unsafe { libc::free(p) };
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_entries(acl: *const List) -> c_int {
    // SAFETY: a list.
    unsafe { &*acl }.entries.len() as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_get_entry(
    acl: *mut List,
    which: c_int,
    entry: *mut *mut Entry,
) -> c_int {
    // SAFETY: a list.
    let acl = unsafe { &mut *acl };
    acl.current = if which == 0 { 1 } else { acl.current + 1 };
    let found = acl.entries.get(acl.current - 1).copied();
    if found.is_none() {
        acl.current = 0;
    }
    // SAFETY: a variable of the caller.
    unsafe { *entry = found.unwrap_or(null_mut()) };
    c_int::from(found.is_some())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_create_entry(acl: *mut *mut List, entry: *mut *mut Entry) -> c_int {
    let new = Box::into_raw(Box::new(Entry {
        tag: 0,
        perm: 0,
        id: UNDEFINED_ID,
    }));
    // SAFETY: a list, and a variable of the caller.
    unsafe {
        (**acl).entries.push(new);
        *entry = new;
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_delete_entry(acl: *mut List, entry: *mut Entry) -> c_int {
    // SAFETY: a list.
    let acl = unsafe { &mut *acl };
    let Some(at) = acl.entries.iter().position(|e| *e == entry) else {
        return fail(Errno::EINVAL, -1);
    };
    acl.entries.remove(at);
    if acl.current > at {
        acl.current -= 1;
    }
    // SAFETY: it was one of ours.
    drop(unsafe { Box::from_raw(entry) });
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_copy_entry(to: *mut Entry, from: *const Entry) -> c_int {
    // SAFETY: two entries, and their list.
    unsafe {
        *to = std::ptr::read(from);
        (*list_of(to)).reorder(to);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_get_tag_type(entry: *const Entry, tag: *mut c_int) -> c_int {
    // SAFETY: an entry and a variable.
    unsafe { *tag = (*entry).tag };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_set_tag_type(entry: *mut Entry, tag: c_int) -> c_int {
    // SAFETY: an entry and its list.
    unsafe {
        (*entry).tag = tag;
        (*list_of(entry)).reorder(entry);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_get_qualifier(entry: *const Entry) -> *mut u32 {
    // SAFETY: an entry, and new memory.
    unsafe {
        if ![AclTag::User as c_int, AclTag::Group as c_int].contains(&(*entry).tag) {
            return fail(Errno::EINVAL, null_mut());
        }
        let p = libc::malloc(4).cast::<u32>();
        *p = (*entry).id;
        p
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_set_qualifier(entry: *mut Entry, id: *const u32) -> c_int {
    // SAFETY: an entry, its list, and a number.
    unsafe {
        (*entry).id = *id;
        (*list_of(entry)).reorder(entry);
    }
    0
}

/// `acl_permset_t` is a pointer to the entry.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_get_permset(entry: *mut Entry, permset: *mut *mut Entry) -> c_int {
    // SAFETY: a variable.
    unsafe { *permset = entry };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_get_perm(permset: *const Entry, perm: c_uint) -> c_int {
    // SAFETY: an entry.
    c_int::from(unsafe { (*permset).perm } & perm as u16 != 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_add_perm(permset: *mut Entry, perm: c_uint) -> c_int {
    // SAFETY: an entry.
    unsafe { (*permset).perm |= perm as u16 };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_delete_perm(permset: *mut Entry, perm: c_uint) -> c_int {
    // SAFETY: an entry.
    unsafe { (*permset).perm &= !(perm as u16) };
    0
}

// Ours

#[unsafe(no_mangle)]
pub extern "C" fn acl_from_mode(mode: libc::mode_t) -> *mut List {
    trace("acl_from_mode");
    List::new(&Acl::from_mode(mode))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_calc_mask(acl: *mut *mut List) -> c_int {
    trace("acl_calc_mask");
    // SAFETY: a list.
    let list = unsafe { &mut **acl };
    let mut ours = match list.ours() {
        Ok(a) => a,
        Err(e) => return fail(e, -1),
    };
    ours.calc_mask();
    let mask = ours.entries.iter().find(|e| e.tag == AclTag::Mask).unwrap();
    // SAFETY: an entry of the list.
    let old = list
        .entries
        .iter()
        .find(|e| unsafe { (***e).tag } == AclTag::Mask as c_int);
    let entry = old.copied().unwrap_or_else(|| {
        let new = Box::into_raw(Box::new(Entry {
            tag: AclTag::Mask as c_int,
            perm: 0,
            id: UNDEFINED_ID,
        }));
        list.entries.push(new);
        new
    });
    // SAFETY: as above.
    unsafe { (*entry).perm = mask.perm.bits() };
    list.reorder(entry);
    0
}

fn acl_type(type_: c_uint) -> Result<AclType> {
    match type_ {
        TYPE_ACCESS => Ok(AclType::Access),
        TYPE_DEFAULT => Ok(AclType::Default),
        _ => Err(Errno::EINVAL),
    }
}

/// Ours take a descriptor.
unsafe fn open(dir: c_int, path: *const c_char, flags: c_int) -> Result<std::os::fd::OwnedFd> {
    let mut o = OFlag::O_PATH | OFlag::O_CLOEXEC;
    if AtFlags::from_bits_truncate(flags).contains(AtFlags::AT_SYMLINK_NOFOLLOW) {
        o |= OFlag::O_NOFOLLOW;
    }
    // SAFETY: a descriptor of the caller, or the working directory, and a string.
    Ok(unsafe {
        openat(
            BorrowedFd::borrow_raw(dir),
            CStr::from_ptr(path),
            o,
            Mode::empty(),
        )
    }?)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_get_file_at(
    dir: c_int,
    path: *const c_char,
    flags: c_int,
    type_: c_uint,
) -> *mut List {
    trace("acl_get_file_at");
    // SAFETY: as the caller says.
    let acl =
        unsafe { open(dir, path, flags) }.and_then(|fd| Acl::get_at(fd.as_fd(), acl_type(type_)?));
    acl.map_or_else(|e| fail(e, null_mut()), |a| List::new(&a))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_set_file_at(
    dir: c_int,
    path: *const c_char,
    flags: c_int,
    type_: c_uint,
    acl: *const List,
) -> c_int {
    trace("acl_set_file_at");
    // SAFETY: as the caller says.
    let r = unsafe {
        open(dir, path, flags).and_then(|fd| (*acl).ours()?.set_at(fd.as_fd(), acl_type(type_)?))
    };
    r.map_or_else(|e| fail(e, -1), |()| 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_to_any_text(
    acl: *const List,
    prefix: *const c_char,
    separator: c_char,
    options: c_int,
) -> *mut c_char {
    // A tool asks for the text of a list that is not there.
    if acl.is_null() {
        return fail(Errno::EINVAL, null_mut());
    }
    // SAFETY: a list.
    let acl = unsafe { &*acl };
    if prefix.is_null() && separator == b',' as c_char && options == TEXT_ABBREVIATE {
        trace("acl_to_any_text");
        let Ok(ours) = acl.ours() else {
            return fail(Errno::EINVAL, null_mut());
        };
        let text = CString::new(ours.to_text()).unwrap();
        // SAFETY: a string.
        return unsafe { libc::strdup(text.as_ptr()) };
    }
    // SAFETY: the arguments of the caller. Its strings have something in front, ours have not.
    acl.with_original(|a| unsafe {
        let text = (original().acl_to_any_text)(a, prefix, separator, options);
        let copy = libc::strdup(text);
        (original().acl_free)(text.cast());
        copy
    })
}

// The real library

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_check(acl: *const List, last: *mut c_int) -> c_int {
    // SAFETY: the arguments of the caller.
    unsafe { (*acl).with_original(|a| (original().acl_check)(a, last)) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_cmp(a: *const List, b: *const List) -> c_int {
    // SAFETY: the arguments of the caller.
    unsafe { (*a).with_original(|a| (*b).with_original(|b| (original().acl_cmp)(a, b))) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_equiv_mode(acl: *const List, mode: *mut libc::mode_t) -> c_int {
    // SAFETY: the arguments of the caller.
    unsafe { (*acl).with_original(|a| (original().acl_equiv_mode)(a, mode)) }
}

#[unsafe(no_mangle)]
pub extern "C" fn acl_error(code: c_int) -> *const c_char {
    // SAFETY: a number.
    unsafe { (original().acl_error)(code) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn acl_delete_def_file_at(
    dir: c_int,
    path: *const c_char,
    flags: c_int,
) -> c_int {
    // SAFETY: the arguments of the caller.
    unsafe { (original().acl_delete_def_file_at)(dir, path, flags) }
}
