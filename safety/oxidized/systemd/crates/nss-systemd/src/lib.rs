//! nss-systemd: the module of glibc's name service switch for users and groups that systemd knows, as with DynamicUser=,
//! from systemd-homed, or from files in /etc/userdb.
//!
//! It runs in any process that looks up a user or a group, and what is said in `sd_shared::nss_util` holds for it.

mod userdb_glue;

use std::ffi::{CStr, c_char, c_int, c_long, c_void};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use libc::{gid_t, uid_t};
use sd_basic::env_util::secure_getenv_bool;
use sd_basic::user_util::{
    GID_NOBODY, NOBODY_GROUP_NAME, NOBODY_USER_NAME, NOLOGIN, PASSWORD_LOCKED_AND_INVALID,
    PASSWORD_SEE_SHADOW, UID_NOBODY, ValidUserFlags, default_root_shell, gid_is_valid,
    synthesize_nobody, uid_is_valid, valid_user_group_name,
};
use sd_basic::{Errno, Result, log_debug_errno};
use sd_shared::nss_util::{NssStatus, nss_protected};
use sd_userdb::user_record_nss::nss_group_record_by_name;
use sd_userdb::userdb::{
    groupdb_iterator_get, membershipdb_all, membershipdb_by_user, membershipdb_iterator_get,
    userdb_iterator_get,
};
use sd_userdb::{
    GroupRecord, UserDBFlags, UserDBIterator, groupdb_all, groupdb_by_name, userdb_all,
};

pub use userdb_glue::Sgrp;
use userdb_glue::{
    Buffer, PasswdStrings, found, members_of, nss_glue_userdb_flags, nss_pack_group_record,
    nss_pack_group_record_shadow, nss_pack_passwd, nss_pack_spwd, nss_pack_user_record,
    nss_pack_user_record_shadow, size_of_strings, userdb_getgrgid, userdb_getgrnam,
    userdb_getpwnam, userdb_getpwuid, userdb_getsgnam, userdb_getspnam,
};

/// Why there is no result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    NotFound,
    /// Ask another module.
    Unavail(Errno),
    /// With `ERANGE`, try again with a larger buffer.
    TryAgain(Errno),
    /// The same for one of the records we make up, where upstream sets the error before it restores `errno`. So if that is
    /// what `errnop` points to, as in glibc, then nobody sees it.
    TryAgainUnseen(Errno),
}

type Lookup<T = ()> = std::result::Result<T, Failure>;

/// # Safety
/// The pointers are valid for a write, as glibc guarantees, and only the calling thread uses them.
unsafe fn entrypoint<T>(
    errnop: *mut c_int,
    result: *mut T,
    f: impl FnOnce() -> Lookup<T>,
) -> NssStatus {
    let r = nss_protected(|| {
        let r = f();
        if let Err(Failure::TryAgainUnseen(e)) = r {
            // SAFETY: that is what the caller guarantees.
            unsafe { *errnop = e as c_int };
        }
        r
    });
    let (status, e) = match r.unwrap_or(Err(Failure::Unavail(Errno::EIO))) {
        Ok(record) => {
            // SAFETY: that is what the caller guarantees.
            unsafe { result.write(record) };
            return NssStatus::Success;
        }
        Err(Failure::NotFound) => return NssStatus::NotFound,
        Err(Failure::TryAgainUnseen(_)) => return NssStatus::TryAgain,
        Err(Failure::Unavail(e)) => (NssStatus::Unavail, e),
        Err(Failure::TryAgain(e)) => (NssStatus::TryAgain, e),
    };
    // This changes errno: usually errnop points to it.
    // SAFETY: that is what the caller guarantees.
    unsafe { *errnop = e as c_int };
    status
}

/// Names that cannot exist are not found. It is not our business to complain about them.
///
/// # Safety
/// `name` is a string that stays as it is during `'a`.
unsafe fn read_name<'a>(name: *const c_char) -> Lookup<&'a str> {
    // SAFETY: that is what the caller guarantees.
    let name = unsafe { CStr::from_ptr(name) };
    let valid = |n: &&str| valid_user_group_name(n, ValidUserFlags::RELAX);
    name.to_str().ok().filter(valid).ok_or(Failure::NotFound)
}

// Root and nobody

/// Those we make up in case they are missing in /etc/passwd or /etc/group. Nobody is ever asked about them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Special {
    Root,
    Nobody,
}

fn special(is_root: bool, is_nobody: bool) -> Lookup<Option<Special>> {
    let special = match (is_root, is_nobody) {
        (true, _) => Special::Root,
        (_, true) => Special::Nobody,
        _ => return Ok(None),
    };
    if secure_getenv_bool("SYSTEMD_NSS_BYPASS_SYNTHETIC") == Ok(true)
        || (special == Special::Nobody && !synthesize_nobody())
    {
        return Err(Failure::NotFound);
    }
    Ok(Some(special))
}

fn special_user_name(name: &str) -> bool {
    name == "root" || name == NOBODY_USER_NAME
}

fn special_group_name(name: &str) -> bool {
    name == "root" || name == NOBODY_GROUP_NAME
}

fn synthesized_passwd(who: Special, buffer: Buffer) -> Lookup<libc::passwd> {
    let (strings, id) = match who {
        Special::Root => {
            let shell = default_root_shell(None);
            (
                PasswdStrings {
                    name: "root",
                    passwd: PASSWORD_SEE_SHADOW,
                    gecos: "Super User",
                    dir: "/root",
                    shell,
                },
                (0, 0),
            )
        }
        Special::Nobody => (
            PasswdStrings {
                name: NOBODY_USER_NAME,
                passwd: PASSWORD_LOCKED_AND_INVALID,
                gecos: "Kernel Overflow User",
                dir: "/",
                shell: NOLOGIN,
            },
            (UID_NOBODY, GID_NOBODY),
        ),
    };
    nss_pack_passwd(&strings, id.0, id.1, buffer).map_err(Failure::TryAgainUnseen)
}

fn synthesized_spwd(who: Special, buffer: Buffer) -> Lookup<libc::spwd> {
    let name = if who == Special::Root {
        "root"
    } else {
        NOBODY_USER_NAME
    };
    nss_pack_spwd(name, PASSWORD_LOCKED_AND_INVALID, buffer).map_err(Failure::TryAgainUnseen)
}

/// `ALIGN()`, with room for so many pointers.
fn aligned_size(strings: &[&str], pointers: usize) -> usize {
    let pointer = size_of::<*mut c_char>();
    (size_of_strings(strings) + pointers * pointer).next_multiple_of(pointer)
}

fn synthesized_group(who: Special, mut buffer: Buffer) -> Lookup<libc::group> {
    let (name, passwd, gid) = match who {
        Special::Root => ("root", PASSWORD_SEE_SHADOW, 0),
        Special::Nobody => (NOBODY_GROUP_NAME, PASSWORD_LOCKED_AND_INVALID, GID_NOBODY),
    };
    let mut pack = || {
        buffer.check_room(aligned_size(&[name, passwd], 1))?;
        Ok(libc::group {
            gr_name: buffer.string(name)?,
            gr_passwd: buffer.string(passwd)?,
            gr_gid: gid,
            gr_mem: buffer.aligned_empty_list()?,
        })
    };
    pack().map_err(Failure::TryAgainUnseen)
}

fn synthesized_sgrp(who: Special, mut buffer: Buffer) -> Lookup<Sgrp> {
    let name = if who == Special::Root {
        "root"
    } else {
        NOBODY_GROUP_NAME
    };
    let mut pack = || {
        buffer.check_room(aligned_size(&[name, PASSWORD_LOCKED_AND_INVALID], 2))?;
        Ok(Sgrp {
            sg_namp: buffer.string(name)?,
            sg_passwd: buffer.string(PASSWORD_LOCKED_AND_INVALID)?,
            sg_adm: buffer.aligned_empty_list()?,
            sg_mem: buffer.aligned_empty_list()?,
        })
    };
    pack().map_err(Failure::TryAgainUnseen)
}

// Lookups

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_systemd_getpwnam_r(
    name: *const c_char,
    pwd: *mut libc::passwd,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
) -> NssStatus {
    let lookup = || {
        // SAFETY: glibc passes a string.
        let name = unsafe { read_name(name)? };
        // SAFETY: the buffer is there for this result only, and has this size.
        let buffer = unsafe { Buffer::new(buffer, buflen) };
        match special(name == "root", name == NOBODY_USER_NAME)? {
            Some(who) => synthesized_passwd(who, buffer),
            None => userdb_getpwnam(name, buffer),
        }
    };
    // SAFETY: glibc passes places for both.
    unsafe { entrypoint(errnop, pwd, lookup) }
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_systemd_getpwuid_r(
    uid: uid_t,
    pwd: *mut libc::passwd,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
) -> NssStatus {
    let lookup = || {
        if !uid_is_valid(uid) {
            return Err(Failure::NotFound);
        }
        // SAFETY: the buffer is there for this result only, and has this size.
        let buffer = unsafe { Buffer::new(buffer, buflen) };
        match special(uid == 0, uid == UID_NOBODY)? {
            Some(who) => synthesized_passwd(who, buffer),
            None => userdb_getpwuid(uid, buffer),
        }
    };
    // SAFETY: glibc passes places for both.
    unsafe { entrypoint(errnop, pwd, lookup) }
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_systemd_getspnam_r(
    name: *const c_char,
    spwd: *mut libc::spwd,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
) -> NssStatus {
    let lookup = || {
        // SAFETY: glibc passes a string.
        let name = unsafe { read_name(name)? };
        // SAFETY: the buffer is there for this result only, and has this size.
        let buffer = unsafe { Buffer::new(buffer, buflen) };
        match special(name == "root", name == NOBODY_USER_NAME)? {
            Some(who) => synthesized_spwd(who, buffer),
            None => userdb_getspnam(name, buffer),
        }
    };
    // SAFETY: glibc passes places for both.
    unsafe { entrypoint(errnop, spwd, lookup) }
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_systemd_getgrnam_r(
    name: *const c_char,
    gr: *mut libc::group,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
) -> NssStatus {
    let lookup = || {
        // SAFETY: glibc passes a string.
        let name = unsafe { read_name(name)? };
        // SAFETY: the buffer is there for this result only, and has this size.
        let buffer = unsafe { Buffer::new(buffer, buflen) };
        match special(name == "root", name == NOBODY_GROUP_NAME)? {
            Some(who) => synthesized_group(who, buffer),
            None => userdb_getgrnam(name, buffer),
        }
    };
    // SAFETY: glibc passes places for both.
    unsafe { entrypoint(errnop, gr, lookup) }
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_systemd_getgrgid_r(
    gid: gid_t,
    gr: *mut libc::group,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
) -> NssStatus {
    let lookup = || {
        if !gid_is_valid(gid) {
            return Err(Failure::NotFound);
        }
        // SAFETY: the buffer is there for this result only, and has this size.
        let buffer = unsafe { Buffer::new(buffer, buflen) };
        match special(gid == 0, gid == GID_NOBODY)? {
            Some(who) => synthesized_group(who, buffer),
            None => userdb_getgrgid(gid, buffer),
        }
    };
    // SAFETY: glibc passes places for both.
    unsafe { entrypoint(errnop, gr, lookup) }
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_systemd_getsgnam_r(
    name: *const c_char,
    sgrp: *mut Sgrp,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
) -> NssStatus {
    let lookup = || {
        // SAFETY: glibc passes a string.
        let name = unsafe { read_name(name)? };
        // SAFETY: the buffer is there for this result only, and has this size.
        let buffer = unsafe { Buffer::new(buffer, buflen) };
        match special(name == "root", name == NOBODY_GROUP_NAME)? {
            Some(who) => synthesized_sgrp(who, buffer),
            None => userdb_getsgnam(name, buffer),
        }
    };
    // SAFETY: glibc passes places for both.
    unsafe { entrypoint(errnop, sgrp, lookup) }
}

// Enumeration

/// The position in one of the four lists. As getpwent_r(3) says, all threads share it.
#[derive(Default)]
struct GetentData {
    iterator: Option<UserDBIterator>,
    /// Groups only: whether we are done with those we know, and go through the memberships in groups of other modules.
    by_membership: bool,
}

// SAFETY: the iterator has reference counts that are not atomic. All references are inside of it, and it is only used
// with the lock of `Getent` held.
unsafe impl Send for GetentData {}

struct Getent(Mutex<GetentData>);

static GETPWENT_DATA: Getent = Getent::new();
static GETGRENT_DATA: Getent = Getent::new();
static GETSPENT_DATA: Getent = Getent::new();
static GETSGENT_DATA: Getent = Getent::new();

/// Root and nobody are left to the files. Such a list is known to be incomplete, we only make them up for lookups.
fn enumeration_flags() -> UserDBFlags {
    nss_glue_userdb_flags()
        | UserDBFlags::DONT_SYNTHESIZE_INTRINSIC
        | UserDBFlags::DONT_SYNTHESIZE_FOREIGN
}

impl Getent {
    const fn new() -> Self {
        Self(Mutex::new(GetentData {
            iterator: None,
            by_membership: false,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, GetentData> {
        // After a panic there may be no iterator, which is a state like any other.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn end(&self) -> NssStatus {
        nss_protected(|| *self.lock() = GetentData::default());
        NssStatus::Success
    }

    fn set(&self, start: impl FnOnce() -> Result<UserDBIterator>) -> NssStatus {
        nss_protected(|| {
            if is_blocked() {
                return NssStatus::NotFound;
            }
            let mut data = self.lock();
            *data = GetentData::default();
            match start() {
                Ok(iterator) => {
                    data.iterator = Some(iterator);
                    NssStatus::Success
                }
                Err(_) => NssStatus::Unavail,
            }
        })
        .unwrap_or(NssStatus::Unavail)
    }

    /// Runs `f`, which takes the next record, with the lock held.
    fn get<T>(&self, f: impl FnOnce(&mut GetentData) -> Lookup<T>) -> Lookup<T> {
        if is_blocked() {
            return Err(Failure::NotFound);
        }
        f(&mut self.lock())
    }
}

/// The iterator, or the error of a list that was not started.
fn started(iterator: &mut Option<UserDBIterator>) -> Lookup<&mut UserDBIterator> {
    iterator.as_mut().ok_or(Failure::Unavail(Errno::EHOSTDOWN))
}

#[unsafe(no_mangle)]
pub extern "C" fn _nss_systemd_endpwent() -> NssStatus {
    GETPWENT_DATA.end()
}

#[unsafe(no_mangle)]
pub extern "C" fn _nss_systemd_endspent() -> NssStatus {
    GETSPENT_DATA.end()
}

#[unsafe(no_mangle)]
pub extern "C" fn _nss_systemd_endgrent() -> NssStatus {
    GETGRENT_DATA.end()
}

#[unsafe(no_mangle)]
pub extern "C" fn _nss_systemd_endsgent() -> NssStatus {
    GETSGENT_DATA.end()
}

#[unsafe(no_mangle)]
pub extern "C" fn _nss_systemd_setpwent(_stayopen: c_int) -> NssStatus {
    GETPWENT_DATA.set(|| userdb_all(None, enumeration_flags()))
}

#[unsafe(no_mangle)]
pub extern "C" fn _nss_systemd_setspent(_stayopen: c_int) -> NssStatus {
    GETSPENT_DATA.set(|| userdb_all(None, enumeration_flags()))
}

#[unsafe(no_mangle)]
pub extern "C" fn _nss_systemd_setgrent(_stayopen: c_int) -> NssStatus {
    GETGRENT_DATA.set(|| groupdb_all(None, enumeration_flags()))
}

#[unsafe(no_mangle)]
pub extern "C" fn _nss_systemd_setsgent(_stayopen: c_int) -> NssStatus {
    GETSGENT_DATA.set(|| groupdb_all(None, enumeration_flags()))
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_systemd_getpwent_r(
    result: *mut libc::passwd,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
) -> NssStatus {
    // SAFETY: the buffer is there for this result only, and has this size.
    let buffer = unsafe { Buffer::new(buffer, buflen) };
    let next = |data: &mut GetentData| {
        let ur = found(userdb_iterator_get(started(&mut data.iterator)?, None))?;
        nss_pack_user_record(&ur, buffer).map_err(Failure::TryAgain)
    };
    // SAFETY: glibc passes places for both.
    unsafe { entrypoint(errnop, result, || GETPWENT_DATA.get(next)) }
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_systemd_getspent_r(
    result: *mut libc::spwd,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
) -> NssStatus {
    // SAFETY: the buffer is there for this result only, and has this size.
    let buffer = unsafe { Buffer::new(buffer, buflen) };
    let next = |data: &mut GetentData| {
        let iterator = started(&mut data.iterator)?;
        loop {
            let ur = found(userdb_iterator_get(iterator, None))?;
            // Nothing is made up for those whose shadow entry we could not read.
            if !ur.incomplete {
                return nss_pack_user_record_shadow(&ur, buffer).map_err(Failure::TryAgain);
            }
        }
    };
    // SAFETY: glibc passes places for both.
    unsafe { entrypoint(errnop, result, || GETSPENT_DATA.get(next)) }
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_systemd_getsgent_r(
    result: *mut Sgrp,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
) -> NssStatus {
    // SAFETY: the buffer is there for this result only, and has this size.
    let buffer = unsafe { Buffer::new(buffer, buflen) };
    let next = |data: &mut GetentData| {
        let iterator = started(&mut data.iterator)?;
        loop {
            let gr = found(groupdb_iterator_get(iterator, None))?;
            if !gr.incomplete {
                return nss_pack_group_record_shadow(&gr, buffer).map_err(Failure::TryAgain);
            }
        }
    };
    // SAFETY: glibc passes places for both.
    unsafe { entrypoint(errnop, result, || GETSGENT_DATA.get(next)) }
}

/// The next group, and members to add to it.
///
/// After the groups we know come those of other modules that we know members of, one entry for each of these. So there can
/// be several entries for a group. That is how others do it as well, callers have to merge them.
fn next_group(data: &mut GetentData) -> Lookup<(GroupRecord, Vec<String>)> {
    let iterator = started(&mut data.iterator)?;
    if !data.by_membership {
        match found(groupdb_iterator_get(iterator, None)) {
            Ok(gr) => {
                let members = match &gr.group_name {
                    Some(name) if !special_group_name(name) => {
                        members_of(name, nss_glue_userdb_flags())?
                    }
                    _ => Vec::new(),
                };
                return Ok((gr, members));
            }
            Err(Failure::NotFound) => {}
            Err(e) => return Err(e),
        }
        data.iterator = None;
        data.iterator = match found(membershipdb_all(nss_glue_userdb_flags())) {
            Ok(iterator) => Some(iterator),
            Err(Failure::NotFound) => None,
            Err(e) => return Err(e),
        };
        data.by_membership = true;
    }
    next_membership(data.iterator.as_mut().ok_or(Failure::NotFound)?)
}

fn next_membership(iterator: &mut UserDBIterator) -> Lookup<(GroupRecord, Vec<String>)> {
    // The other modules are asked by means of glibc, which must not ask us in turn.
    let mut blocked = None;
    loop {
        let (user, group) = found(membershipdb_iterator_get(iterator))?;
        if special_user_name(&user) || special_group_name(&group) {
            continue;
        }
        if blocked.is_none() {
            blocked = Some(Blocked::new().map_err(Failure::Unavail)?);
        }
        match nss_group_record_by_name(&group, false) {
            Ok(gr) => return Ok((gr, vec![user])),
            Err(Errno::ESRCH) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to do NSS check for group '{group}', ignoring");
            }
        }
    }
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_systemd_getgrent_r(
    result: *mut libc::group,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
) -> NssStatus {
    // SAFETY: the buffer is there for this result only, and has this size.
    let buffer = unsafe { Buffer::new(buffer, buflen) };
    let next = |data: &mut GetentData| {
        let (gr, members) = next_group(data)?;
        nss_pack_group_record(&gr, &members, buffer).map_err(Failure::TryAgain)
    };
    // SAFETY: glibc passes places for both.
    unsafe { entrypoint(errnop, result, || GETGRENT_DATA.get(next)) }
}

/// The list of groups that `initgroups_dyn()` adds to. It belongs to glibc, which has allocated it with `malloc()`.
struct Groups<'a> {
    start: &'a mut c_long,
    size: &'a mut c_long,
    groups: &'a mut *mut gid_t,
    /// Or not positive, for no limit.
    limit: c_long,
}

impl Groups<'_> {
    /// Returns false if the limit is reached.
    fn push(&mut self, gid: gid_t) -> Result<bool> {
        if *self.start >= *self.size {
            if self.limit > 0 && *self.size >= self.limit {
                return Ok(false);
            }
            self.grow()?;
        }
        // SAFETY: `start` is less than `size`, and there are as many elements.
        unsafe { self.groups.wrapping_offset(*self.start as isize).write(gid) };
        *self.start += 1;
        Ok(true)
    }

    fn grow(&mut self) -> Result {
        let mut size = self.start.checked_mul(2).ok_or(Errno::ENOMEM)?;
        if self.limit > 0 {
            size = size.min(self.limit);
        }
        // With 0 this would free the list.
        let n = usize::try_from(size)
            .ok()
            .filter(|n| *n > 0)
            .ok_or(Errno::ENOMEM)?;
        // SAFETY: that is how it was allocated.
        let groups: *mut c_void =
            unsafe { libc::reallocarray((*self.groups).cast(), n, size_of::<gid_t>()) };
        if groups.is_null() {
            return Err(Errno::ENOMEM);
        }
        *self.groups = groups.cast();
        *self.size = size;
        Ok(())
    }
}

fn initgroups(user_name: &str, gid: gid_t, groups: &mut Groups) -> Lookup {
    // Nobody can add these two to groups, as we do not look them up either.
    if special_user_name(user_name) || is_blocked() {
        return Err(Failure::NotFound);
    }
    // That there are no memberships is an error here, too.
    let mut iterator =
        membershipdb_by_user(user_name, nss_glue_userdb_flags()).map_err(Failure::Unavail)?;
    let mut any = false;
    loop {
        let group = match found(membershipdb_iterator_get(&mut iterator)) {
            Ok((_, group)) => group,
            Err(Failure::NotFound) => break,
            Err(e) => return Err(e),
        };
        // Other modules may be the ones that know the group. So this may ask us again.
        let flags =
            (nss_glue_userdb_flags() - UserDBFlags::EXCLUDE_NSS) | UserDBFlags::SUPPRESS_SHADOW;
        let g = match groupdb_by_name(&group, None, flags) {
            Ok(g) => g,
            Err(Errno::ESRCH) => continue,
            Err(e) => {
                log_debug_errno!(e, "Failed to resolve group '{group}', ignoring");
                continue;
            }
        };
        if g.gid == gid {
            continue;
        }
        if !groups.push(g.gid).map_err(Failure::TryAgain)? {
            break;
        }
        any = true;
    }
    if any { Ok(()) } else { Err(Failure::NotFound) }
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_systemd_initgroups_dyn(
    user_name: *const c_char,
    gid: gid_t,
    start: *mut c_long,
    size: *mut c_long,
    groupsp: *mut *mut gid_t,
    limit: c_long,
    errnop: *mut c_int,
) -> NssStatus {
    let lookup = || {
        // SAFETY: glibc passes a string.
        let name = unsafe { read_name(user_name)? };
        let mut groups = Groups {
            // SAFETY: a variable of glibc, which waits for us.
            start: unsafe { &mut *start },
            // SAFETY: as above.
            size: unsafe { &mut *size },
            // SAFETY: as above.
            groups: unsafe { &mut *groupsp },
            limit,
        };
        initgroups(name, gid, &mut groups)
    };
    // SAFETY: glibc passes a place for the error, and no bytes are written for the result.
    unsafe { entrypoint(errnop, std::ptr::dangling_mut(), lookup) }
}

// The block

/// The POSIX threads return their errors.
fn result(r: c_int) -> Result {
    if r == 0 {
        Ok(())
    } else {
        Err(Errno::from_raw(r))
    }
}

/// How often the thread has blocked us. This is not a `thread_local`: a module that is loaded later gets the memory for
/// these at the first access, and glibc ends the process if there is none left.
fn blocked_key() -> Result<libc::pthread_key_t> {
    static KEY: OnceLock<Result<libc::pthread_key_t>> = OnceLock::new();
    *KEY.get_or_init(|| {
        let mut key = 0;
        // The value is the number itself, so that nothing has to be freed.
        // SAFETY: the place for the key is ours. It is never deleted, since this module stays loaded.
        result(unsafe { libc::pthread_key_create(&raw mut key, None) }).map(|()| key)
    })
}

/// Asks us to stay out of the lookups of this thread, as many times as this is called with `true`, until it was called as
/// often with `false`. For systemd itself, glibc does not know it.
#[unsafe(no_mangle)]
pub extern "C" fn _nss_systemd_block(b: bool) -> c_int {
    let r = blocked_key().and_then(|key| {
        // SAFETY: the key is valid.
        let blocked = unsafe { libc::pthread_getspecific(key) }.addr();
        let blocked = if b {
            blocked.checked_add(1)
        } else {
            blocked.checked_sub(1)
        }
        .ok_or(Errno::EOVERFLOW)?;
        // SAFETY: the key is valid, and the pointer is never followed.
        let r = result(unsafe {
            libc::pthread_setspecific(key, std::ptr::without_provenance(blocked))
        });
        // Whoever unblocks cannot do anything about it.
        if b { r } else { Ok(()) }
    });
    r.map_or_else(|e| -(e as c_int), |()| b.into())
}

#[unsafe(no_mangle)]
pub extern "C" fn _nss_systemd_is_blocked() -> bool {
    // SAFETY: the key is valid.
    blocked_key().is_ok_and(|key| !unsafe { libc::pthread_getspecific(key) }.is_null())
}

fn is_blocked() -> bool {
    _nss_systemd_is_blocked()
}

/// Blocks this module in the thread as long as it exists.
struct Blocked(());

impl Blocked {
    fn new() -> Result<Self> {
        let r = _nss_systemd_block(true);
        if r < 0 {
            Err(Errno::from_raw(-r))
        } else {
            Ok(Self(()))
        }
    }
}

impl Drop for Blocked {
    fn drop(&mut self) {
        _nss_systemd_block(false);
    }
}

#[cfg(test)]
mod tests;
