//! `pam_modutil_*()`: what modules do again and again.
#![allow(
    clippy::missing_safety_doc,
    clippy::multiple_unsafe_ops_per_block,
    reason = "whatever a function does with its arguments is allowed by the same promise of its caller, which is in the manual pages of libpam"
)]

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{BufRead, BufReader};
use std::os::unix::ffi::OsStrExt;
use std::ptr;

use libc::{gid_t, group, passwd, spwd, uid_t};
use sd_basic::Errno;
use sd_basic::log::{LOG_CRIT, LOG_ERR, LOG_NOTICE, LOG_WARNING};
use sd_basic::pam_util::*;
use sd_basic::user_util::Passwd;

use crate::capi::strdup;
use crate::handle::{Handle, free_string, log_without_handle};

const INITIAL_LENGTH: usize = 0x400;
const ABSURD_LENGTH: usize = 0x40001;
const MAX_GROUPS: c_int = 65536;

/// Logs also without a handle.
unsafe fn log(pamh: *const PamHandle, level: c_int, message: &str) {
    // SAFETY: up to the module.
    match unsafe { pamh.cast::<Handle>().as_ref() } {
        Some(handle) => handle.log(level, message),
        None => log_without_handle(level, message),
    }
}

/// `%m`
fn last_error() -> &'static str {
    Errno::last().desc()
}

/// Asks the C library with a buffer that is large enough. The answer is at the beginning of it, and belongs to the handle.
///
/// # Safety
///
/// `ask` fills in the structure, uses as much of the buffer after it as said, and stores the pointer to the structure if there is an answer.
unsafe fn look_up<T>(
    pamh: *mut PamHandle,
    name: &str,
    cleanup: PamCleanup,
    mut ask: impl FnMut(*mut T, *mut c_char, usize, *mut *mut T) -> c_int,
) -> *mut T {
    let mut length = INITIAL_LENGTH;
    while length < ABSURD_LENGTH {
        // SAFETY: a size that is not 0. malloc() aligns for every type.
        let buffer = unsafe { libc::malloc(size_of::<T>() + length) }.cast::<T>();
        if buffer.is_null() {
            return ptr::null_mut();
        }
        let mut result = ptr::null_mut();
        // SAFETY: there are `length` bytes after the structure.
        let rest = unsafe { buffer.add(1) }.cast::<c_char>();
        let r = ask(buffer, rest, length, &raw mut result);
        if r == 0 && result == buffer {
            // SAFETY: up to the module.
            if unsafe { keep(pamh, name, buffer.cast(), cleanup) } {
                return buffer;
            }
            // SAFETY: the function frees it, and nobody else has it.
            unsafe { cleanup(pamh, buffer.cast(), 0) };
            return ptr::null_mut();
        }
        // SAFETY: from malloc(), and nobody has it.
        unsafe { libc::free(buffer.cast()) };
        if !matches!(r, libc::ERANGE | libc::EINTR) {
            break;
        }
        length <<= 4;
    }
    ptr::null_mut()
}

/// Stores the data under the first free name. Without a handle it stays forever.
unsafe fn keep(pamh: *mut PamHandle, name: &str, data: *mut c_void, cleanup: PamCleanup) -> bool {
    // SAFETY: up to the module.
    let Some(handle) = (unsafe { pamh.cast::<Handle>().as_ref() }) else {
        return true;
    };
    for i in 0..c_int::MAX {
        let Ok(name) = CString::new(format!("_pammodutil_{name}_{i}")) else {
            return false;
        };
        match handle.data(&name) {
            Ok(_) => {}
            Err(PAM_NO_MODULE_DATA) => {
                // SAFETY: the function is the right one.
                let r = unsafe { handle.set_data(&name, data, Some(cleanup)) };
                return r == PAM_SUCCESS;
            }
            Err(_) => return false,
        }
    }
    false
}

unsafe extern "C" fn cleanup(_: *mut PamHandle, data: *mut c_void, _: c_int) {
    // SAFETY: only for data from malloc().
    unsafe { libc::free(data) };
}

macro_rules! cleanup_with_password {
    ($name:ident, $type:ty, $password:ident) => {
        unsafe extern "C" fn $name(_: *mut PamHandle, data: *mut c_void, _: c_int) {
            // SAFETY: only for this structure from malloc(), with a string that is behind it.
            unsafe {
                if let Some(entry) = data.cast::<$type>().as_ref()
                    && !entry.$password.is_null()
                {
                    libc::explicit_bzero(entry.$password.cast(), libc::strlen(entry.$password));
                }
                libc::free(data);
            }
        }
    };
}

cleanup_with_password!(cleanup_passwd, passwd, pw_passwd);
cleanup_with_password!(cleanup_group, group, gr_passwd);
cleanup_with_password!(cleanup_shadow, spwd, sp_pwdp);

macro_rules! by_name {
    ($name:ident, $type:ty, $label:literal, $ask:ident, $cleanup:ident) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(pamh: *mut PamHandle, name: *const c_char) -> *mut $type {
            if name.is_null() {
                return ptr::null_mut();
            }
            // SAFETY: up to the module.
            unsafe {
                let label = CStr::from_ptr(name).to_string_lossy();
                let label = format!(concat!($label, "_{}"), label);
                look_up(pamh, &label, $cleanup, |entry, buffer, length, result| {
                    libc::$ask(name, entry, buffer, length, result)
                })
            }
        }
    };
}

macro_rules! by_id {
    ($name:ident, $type:ty, $label:literal, $ask:ident, $cleanup:ident) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(pamh: *mut PamHandle, id: u32) -> *mut $type {
            let label = format!(concat!($label, "_{}"), id);
            // SAFETY: up to the module.
            unsafe {
                look_up(pamh, &label, $cleanup, |entry, buffer, length, result| {
                    libc::$ask(id, entry, buffer, length, result)
                })
            }
        }
    };
}

by_name!(
    pam_modutil_getpwnam,
    passwd,
    "getpwnam",
    getpwnam_r,
    cleanup_passwd
);
by_name!(
    pam_modutil_getgrnam,
    group,
    "getgrnam",
    getgrnam_r,
    cleanup_group
);
by_name!(
    pam_modutil_getspnam,
    spwd,
    "getspnam",
    getspnam_r,
    cleanup_shadow
);
by_id!(
    pam_modutil_getpwuid,
    passwd,
    "getpwuid",
    getpwuid_r,
    cleanup_passwd
);
by_id!(
    pam_modutil_getgrgid,
    group,
    "getgrgid",
    getgrgid_r,
    cleanup_group
);

/// `pam_modutil_user_in_group_common()`
unsafe fn in_group(user: *const passwd, group: *const group) -> c_int {
    // SAFETY: NULL, or from the functions above.
    let (Some(user), Some(group)) = (unsafe { user.as_ref() }, unsafe { group.as_ref() }) else {
        return 0;
    };
    if user.pw_gid == group.gr_gid {
        return 1;
    }
    let mut member = group.gr_mem;
    // SAFETY: a list of strings that ends with NULL, or none.
    unsafe {
        while !member.is_null() && !(*member).is_null() {
            if libc::strcmp(user.pw_name, *member) == 0 {
                return 1;
            }
            member = member.add(1);
        }
    }

    let mut n = 100;
    loop {
        let room = n;
        let mut list: Vec<gid_t> = vec![0; usize::try_from(room).unwrap_or(0)];
        // SAFETY: a string, and room for as many groups as said.
        let r =
            unsafe { libc::getgrouplist(user.pw_name, user.pw_gid, list.as_mut_ptr(), &raw mut n) };
        if r >= 0 {
            let n = usize::try_from(n).unwrap_or(0);
            return list.iter().take(n).any(|g| *g == group.gr_gid).into();
        }
        if n <= 0 || n == room || n > MAX_GROUPS {
            return 0;
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_modutil_user_in_group_nam_nam(
    pamh: *mut PamHandle,
    user: *const c_char,
    group: *const c_char,
) -> c_int {
    // SAFETY: up to the module.
    unsafe {
        in_group(
            pam_modutil_getpwnam(pamh, user),
            pam_modutil_getgrnam(pamh, group),
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_modutil_user_in_group_nam_gid(
    pamh: *mut PamHandle,
    user: *const c_char,
    group: gid_t,
) -> c_int {
    // SAFETY: up to the module.
    unsafe {
        in_group(
            pam_modutil_getpwnam(pamh, user),
            pam_modutil_getgrgid(pamh, group),
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_modutil_user_in_group_uid_nam(
    pamh: *mut PamHandle,
    user: uid_t,
    group: *const c_char,
) -> c_int {
    // SAFETY: up to the module.
    unsafe {
        in_group(
            pam_modutil_getpwuid(pamh, user),
            pam_modutil_getgrnam(pamh, group),
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_modutil_user_in_group_uid_gid(
    pamh: *mut PamHandle,
    user: uid_t,
    group: gid_t,
) -> c_int {
    // SAFETY: up to the module.
    unsafe {
        in_group(
            pam_modutil_getpwuid(pamh, user),
            pam_modutil_getgrgid(pamh, group),
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_modutil_getlogin(pamh: *mut PamHandle) -> *const c_char {
    const NAME: &CStr = c"_pammodutil_getlogin";
    // SAFETY: up to the module.
    let Some(handle) = (unsafe { Handle::from_ptr(pamh, "pam_get_data") }) else {
        return ptr::null();
    };
    if let Ok(p) = handle.data(NAME) {
        return p.cast();
    }
    // SAFETY: returns NULL or a string that is valid until the next call.
    let name = unsafe { libc::getlogin() };
    if name.is_null() {
        return ptr::null();
    }
    // SAFETY: as above.
    let copy = strdup(unsafe { CStr::from_ptr(name) }.to_bytes());
    // SAFETY: the function frees what comes from malloc().
    if copy.is_null() || unsafe { handle.set_data(NAME, copy.cast(), Some(cleanup)) } != PAM_SUCCESS
    {
        // SAFETY: NULL, or still ours.
        unsafe { free_string(copy) };
        return ptr::null();
    }
    copy
}

/// Repeats `step` until there is an error, the end, or nothing left to do.
fn complete(count: c_int, mut step: impl FnMut(usize, usize) -> isize) -> c_int {
    let Ok(count) = usize::try_from(count) else {
        Errno::EINVAL.set();
        return -1;
    };
    let mut done = 0;
    while done < count {
        match step(done, count - done) {
            0 => break,
            n if n < 0 => {
                if Errno::last() != Errno::EINTR {
                    return -1;
                }
            }
            n => done += n.unsigned_abs(),
        }
    }
    c_int::try_from(done).unwrap_or(c_int::MAX)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_modutil_read(fd: c_int, buffer: *mut c_char, count: c_int) -> c_int {
    // SAFETY: the module says how large its buffer is.
    complete(count, |at, n| unsafe {
        libc::read(fd, buffer.add(at).cast(), n)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_modutil_write(
    fd: c_int,
    buffer: *const c_char,
    count: c_int,
) -> c_int {
    // SAFETY: the module says how large its buffer is.
    complete(count, |at, n| unsafe {
        libc::write(fd, buffer.add(at).cast(), n)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_modutil_audit_write(
    pamh: *mut PamHandle,
    kind: c_int,
    message: *const c_char,
    retval: c_int,
) -> c_int {
    // SAFETY: up to the module.
    let Some(handle) = (unsafe { Handle::from_ptr(pamh, "pam_modutil_audit_write") }) else {
        return PAM_SYSTEM_ERR;
    };
    if message.is_null() {
        return PAM_SYSTEM_ERR;
    }
    // SAFETY: up to the module.
    let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    match crate::dispatch::write_audit(handle, kind, &format!("PAM:{message}"), retval) {
        Ok(_) => PAM_SUCCESS,
        Err(e) => e.unwrap_or(retval),
    }
}

/// `struct pam_modutil_privs`
#[repr(C)]
pub struct Privileges {
    grplist: *mut gid_t,
    number_of_groups: c_int,
    allocated: c_int,
    old_gid: gid_t,
    old_uid: uid_t,
    is_dropped: c_int,
}

const DROPPED: c_int = 0x1004_000a;
const NOTHING_TO_DROP: c_int = 0xdead_000a_u32.cast_signed();

/// Whether that worked is only to be seen from a second call, which returns what the first one has set.
fn set_fsuid(uid: uid_t) -> (uid_t, bool) {
    // SAFETY: plain system calls.
    unsafe {
        let old = libc::setfsuid(uid).cast_unsigned();
        (old, libc::setfsuid(uid).cast_unsigned() == uid)
    }
}

fn set_fsgid(gid: gid_t) -> (gid_t, bool) {
    // SAFETY: plain system calls.
    unsafe {
        let old = libc::setfsgid(gid).cast_unsigned();
        (old, libc::setfsgid(gid).cast_unsigned() == gid)
    }
}

impl Privileges {
    /// Returns what the functions return after an error.
    unsafe fn clean_up(&mut self) -> c_int {
        if self.allocated != 0 {
            self.allocated = 0;
            // SAFETY: then the list comes from calloc().
            unsafe { libc::free(self.grplist.cast()) };
        }
        self.grplist = ptr::null_mut();
        self.number_of_groups = 0;
        -1
    }

    unsafe fn restore_groups(&self) -> bool {
        let n = usize::try_from(self.number_of_groups).unwrap_or(0);
        // SAFETY: the list has that many entries.
        unsafe { libc::setgroups(n, self.grplist) == 0 }
    }
}

/// For a while, files are used as the user. Whoever is not root, or shall become it, stays what they are.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_modutil_drop_priv(
    pamh: *mut PamHandle,
    p: *mut Privileges,
    pw: *const passwd,
) -> c_int {
    // SAFETY: the module has room for a list of groups, a user, and a handle.
    unsafe {
        let (Some(p), Some(pw)) = (p.as_mut(), pw.as_ref()) else {
            return -1;
        };
        let error =
            |level, message: &str| log(pamh, level, &format!("pam_modutil_drop_priv: {message}"));
        if p.is_dropped != 0 {
            error(LOG_CRIT, "called with dropped privileges");
            return -1;
        }
        if libc::geteuid() != 0 || pw.pw_uid == 0 {
            p.is_dropped = NOTHING_TO_DROP;
            return 0;
        }
        if p.grplist.is_null() || p.number_of_groups <= 0 {
            error(LOG_CRIT, "called without room for supplementary groups");
            return -1;
        }
        let n = libc::getgroups(0, ptr::null_mut());
        if n < 0 {
            error(LOG_ERR, &format!("getgroups failed: {}", last_error()));
            return -1;
        }
        p.allocated = 0;
        if n > p.number_of_groups {
            p.grplist = libc::calloc(n.unsigned_abs() as usize, size_of::<gid_t>()).cast();
            if p.grplist.is_null() {
                log(pamh, LOG_CRIT, "out of memory");
                return p.clean_up();
            }
            p.allocated = 1;
            p.number_of_groups = n;
        }
        let n = libc::getgroups(p.number_of_groups, p.grplist);
        if n < 0 {
            error(LOG_ERR, &format!("getgroups failed: {}", last_error()));
            return p.clean_up();
        }
        p.number_of_groups = n;

        // Nothing is left half done: what has worked is taken back if a later step does not.
        if libc::initgroups(pw.pw_name, pw.pw_gid) != 0 {
            error(LOG_WARNING, &format!("initgroups failed: {}", last_error()));
            if libc::setgroups(0, ptr::null()) != 0 {
                error(LOG_ERR, &format!("setgroups failed: {}", last_error()));
                return p.clean_up();
            }
        }
        let (old, changed) = set_fsgid(pw.pw_gid);
        p.old_gid = old;
        if !changed {
            error(LOG_ERR, &format!("change_gid failed: {}", last_error()));
            p.restore_groups();
            return p.clean_up();
        }
        let (old, changed) = set_fsuid(pw.pw_uid);
        p.old_uid = old;
        if !changed {
            error(LOG_ERR, &format!("change_uid failed: {}", last_error()));
            set_fsgid(p.old_gid);
            p.restore_groups();
            return p.clean_up();
        }
        p.is_dropped = DROPPED;
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_modutil_regain_priv(
    pamh: *mut PamHandle,
    p: *mut Privileges,
) -> c_int {
    // SAFETY: the module has what the function above has filled in, and a handle.
    unsafe {
        let Some(p) = p.as_mut() else {
            return -1;
        };
        let error =
            |level, message: &str| log(pamh, level, &format!("pam_modutil_regain_priv: {message}"));
        match p.is_dropped {
            NOTHING_TO_DROP => {
                p.is_dropped = 0;
                return 0;
            }
            DROPPED => {}
            _ => {
                error(LOG_CRIT, "called with invalid state");
                return -1;
            }
        }
        if !set_fsuid(p.old_uid).1 {
            error(LOG_ERR, &format!("change_uid failed: {}", last_error()));
            return p.clean_up();
        }
        if !set_fsgid(p.old_gid).1 {
            error(LOG_ERR, &format!("change_gid failed: {}", last_error()));
            return p.clean_up();
        }
        if !p.restore_groups() {
            error(LOG_ERR, &format!("setgroups failed: {}", last_error()));
            return p.clean_up();
        }
        p.is_dropped = 0;
        p.clean_up();
        0
    }
}

const IGNORE_FD: c_int = 0;
const PIPE_FD: c_int = 1;
const NULL_FD: c_int = 2;

/// Puts a new descriptor in place of `fd`: a pipe that nobody writes to or reads from, or /dev/null.
unsafe fn redirect(pamh: *mut PamHandle, mode: c_int, fd: c_int, name: &str) -> Result<(), ()> {
    // SAFETY: all descriptors are new ones, apart from `fd`, which the module gives up. `pamh` is up to the module.
    unsafe {
        let new = match mode {
            PIPE_FD => {
                let mut pipe = [0; 2];
                if libc::pipe(pipe.as_mut_ptr()) < 0 {
                    log(
                        pamh,
                        LOG_ERR,
                        &format!("Could not create pipe: {}", last_error()),
                    );
                    return Err(());
                }
                libc::close(pipe[1]);
                pipe[0]
            }
            NULL_FD => {
                let null = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY);
                if null < 0 {
                    log(
                        pamh,
                        LOG_ERR,
                        &format!("open of /dev/null failed: {}", last_error()),
                    );
                    return Err(());
                }
                null
            }
            _ => return Ok(()),
        };
        if new == fd {
            return Ok(());
        }
        let r = libc::dup2(new, fd);
        if r != fd {
            log(
                pamh,
                LOG_ERR,
                &format!("dup2 of {name} failed: {}", last_error()),
            );
        }
        libc::close(new);
        if r == fd { Ok(()) } else { Err(()) }
    }
}

/// For a program that a module is about to execute: it gets nothing but standard input, output and error, and these only if the module says so.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_modutil_sanitize_helper_fds(
    pamh: *mut PamHandle,
    stdin_mode: c_int,
    stdout_mode: c_int,
    stderr_mode: c_int,
) -> c_int {
    // Standard input is a pipe in any case, so that the program sees its end.
    let stdin_mode = if stdin_mode == IGNORE_FD {
        IGNORE_FD
    } else {
        PIPE_FD
    };
    // SAFETY: up to the module.
    let r = unsafe {
        redirect(pamh, stdin_mode, libc::STDIN_FILENO, "stdin")
            .and_then(|()| redirect(pamh, stdout_mode, libc::STDOUT_FILENO, "stdout"))
            .and_then(|()| {
                if stderr_mode == IGNORE_FD || stdout_mode != stderr_mode {
                    return redirect(pamh, stderr_mode, libc::STDERR_FILENO, "stderr");
                }
                if libc::dup2(libc::STDOUT_FILENO, libc::STDERR_FILENO) != libc::STDERR_FILENO {
                    log(
                        pamh,
                        LOG_ERR,
                        &format!("dup2 of stderr failed: {}", last_error()),
                    );
                    return Err(());
                }
                Ok(())
            })
    };
    if r.is_err() {
        return -1;
    }
    let first = libc::STDERR_FILENO.unsigned_abs() + 1;
    // SAFETY: the module wants them to be closed.
    unsafe {
        if libc::close_range(first, u32::MAX, libc::CLOSE_RANGE_UNSHARE.cast_signed()) != 0 {
            for fd in 3..65536 {
                libc::close(fd);
            }
        }
    }
    0
}

/// The value of a key in a file like /etc/login.defs. The caller frees it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_modutil_search_key(
    _pamh: *mut PamHandle,
    file_name: *const c_char,
    key: *const c_char,
) -> *mut c_char {
    if file_name.is_null() || key.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: up to the module.
    let (file, key) = unsafe { (CStr::from_ptr(file_name), CStr::from_ptr(key)) };
    search_key(file, key.to_bytes()).map_or(ptr::null_mut(), |v| strdup(&v))
}

pub(crate) fn search_key(file: &CStr, key: &[u8]) -> Option<Vec<u8>> {
    let contents = std::fs::read(std::path::Path::new(std::ffi::OsStr::from_bytes(
        file.to_bytes(),
    )))
    .ok()?;
    let space = |c: &u8| c.is_ascii_whitespace() || *c == 0x0b;
    for line in contents.split(|c| *c == b'\n') {
        let line = line
            .split(|c| matches!(c, 0 | b'#'))
            .next()
            .unwrap_or_default();
        let start = line.iter().position(|c| !space(c));
        let Some(line) = start.map(|i| &line[i..]) else {
            continue;
        };
        let end = line.iter().position(|c| matches!(c, b' ' | b'\t' | b'='));
        let (name, value) = line.split_at(end.unwrap_or(line.len()));
        if name.eq_ignore_ascii_case(key) {
            let start = value.iter().position(|c| !space(c) && *c != b'=');
            return Some(start.map_or_else(Vec::new, |i| value[i..].to_vec()));
        }
    }
    None
}

/// Whether the user is in the file itself, no matter what NSS says. Reads all of it, so that the time says nothing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_modutil_check_user_in_passwd(
    pamh: *mut PamHandle,
    user_name: *const c_char,
    file_name: *const c_char,
) -> c_int {
    if user_name.is_null() {
        return PAM_SERVICE_ERR;
    }
    // SAFETY: up to the module.
    let user = unsafe { CStr::from_ptr(user_name) }.to_bytes();
    if user.is_empty() {
        // SAFETY: up to the module.
        unsafe { log(pamh, LOG_NOTICE, "user name is not valid") };
        return PAM_SERVICE_ERR;
    }
    // "root:x" is not a user, even if there is a line that begins with "root:x:".
    if user.contains(&b':') {
        return PAM_PERM_DENIED;
    }
    let file = if file_name.is_null() {
        c"/etc/passwd"
    } else {
        // SAFETY: up to the module.
        unsafe { CStr::from_ptr(file_name) }
    };
    let opened = std::fs::File::open(std::ffi::OsStr::from_bytes(file.to_bytes()));
    let Ok(opened) = opened else {
        let message = format!("error opening {}: {}", file.to_string_lossy(), last_error());
        // SAFETY: up to the module.
        unsafe { log(pamh, LOG_ERR, &message) };
        return PAM_SERVICE_ERR;
    };
    let mut found = false;
    for line in BufReader::new(opened).split(b'\n').map_while(Result::ok) {
        found |= line.strip_prefix(user).is_some_and(|r| r.starts_with(b":"));
    }
    if found { PAM_SUCCESS } else { PAM_PERM_DENIED }
}

/// While this exists, files are used as somebody else, if we are root. [`end`](Self::end) says whether everything is as before.
pub(crate) struct AsUser<'a> {
    handle: &'a Handle,
    privileges: Privileges,
    /// Where `privileges` keeps the groups, unless there are more.
    _groups: Vec<gid_t>,
}

impl<'a> AsUser<'a> {
    pub(crate) fn become_user(handle: &'a Handle, user: &Passwd) -> Result<Self, Errno> {
        let name = CString::new(&*user.name).map_err(|_nul| Errno::EINVAL)?;
        let mut groups = vec![0; 64];
        let mut privileges = Privileges {
            grplist: groups.as_mut_ptr(),
            number_of_groups: 64,
            allocated: 0,
            old_gid: gid_t::MAX,
            old_uid: uid_t::MAX,
            is_dropped: 0,
        };
        let pw = passwd {
            pw_name: name.as_ptr().cast_mut(),
            pw_passwd: ptr::null_mut(),
            pw_uid: user.uid,
            pw_gid: user.gid,
            pw_gecos: ptr::null_mut(),
            pw_dir: ptr::null_mut(),
            pw_shell: ptr::null_mut(),
        };
        // SAFETY: all of them live longer than the call, and it only uses the name and the IDs.
        if unsafe { pam_modutil_drop_priv(handle.as_ptr(), &raw mut privileges, &raw const pw) }
            != 0
        {
            return Err(Errno::EPERM);
        }
        Ok(Self {
            handle,
            privileges,
            _groups: groups,
        })
    }

    pub(crate) fn end(mut self) -> Result<(), Errno> {
        // SAFETY: from the function above.
        let r = unsafe { pam_modutil_regain_priv(self.handle.as_ptr(), &raw mut self.privileges) };
        if r == 0 { Ok(()) } else { Err(Errno::EPERM) }
    }
}
