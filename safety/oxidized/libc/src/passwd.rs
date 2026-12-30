//! Users and groups: the files in `/etc`, and after them a module that is linked into the program, if there is one.
//!
//! glibc loads the modules that `/etc/nsswitch.conf` names. Here the order is always `files systemd`, where `systemd` stands for the functions that
//! `libnss_systemd.so.2` has. A program that links them gets the users of all services with the interface `io.systemd.UserDatabase`. Users of
//! modules in C, such as LDAP or sssd, come through that as well, if systemd-userdbd has the C library that these modules need.
use crate::errno::{fail, get, set};
use crate::sync::Lock;
use crate::util::{bytes, global, number, Buffer, File};
use core::arch::naked_asm;
use core::ffi::{c_char, c_int, c_long};
use core::ptr::null_mut;
use libc::{gid_t, group, passwd, spwd, uid_t, EINVAL, ENOENT, ENOMEM, ERANGE};

/// `struct sgrp`, a group's entry in `/etc/gshadow`.
#[repr(C)]
pub struct Sgrp {
    name: *mut c_char,
    password: *mut c_char,
    administrators: *mut *mut c_char,
    members: *mut *mut c_char,
}

/// `enum nss_status`
const SUCCESS: c_int = 1;
const TRY_AGAIN: c_int = -2;

macro_rules! module {
    ($($name:ident $symbol:literal;)*) => {$(
        /// The address of the function, or null if the program does not have it.
        #[unsafe(naked)]
        extern "C" fn $name() -> *const () {
            naked_asm!(concat!(".weak ", $symbol), concat!("mov rax, [rip + ", $symbol, "@GOTPCREL]"), "ret")
        }
    )*};
}

module! {
    module_getpwnam "_nss_systemd_getpwnam_r";
    module_getpwuid "_nss_systemd_getpwuid_r";
    module_getgrnam "_nss_systemd_getgrnam_r";
    module_getgrgid "_nss_systemd_getgrgid_r";
    module_getspnam "_nss_systemd_getspnam_r";
    module_getsgnam "_nss_systemd_getsgnam_r";
    module_setpwent "_nss_systemd_setpwent";
    module_getpwent "_nss_systemd_getpwent_r";
    module_endpwent "_nss_systemd_endpwent";
    module_setgrent "_nss_systemd_setgrent";
    module_getgrent "_nss_systemd_getgrent_r";
    module_endgrent "_nss_systemd_endgrent";
    module_initgroups "_nss_systemd_initgroups_dyn";
}

type ByName<T> =
    unsafe extern "C" fn(*const c_char, *mut T, *mut c_char, usize, *mut c_int) -> c_int;
type ById<T> = unsafe extern "C" fn(u32, *mut T, *mut c_char, usize, *mut c_int) -> c_int;
type Next<T> = unsafe extern "C" fn(*mut T, *mut c_char, usize, *mut c_int) -> c_int;

/// What a line of one of the files is parsed into, with its strings in the caller's buffer. `None` if that is too small.
trait Entry: Sized {
    const FILE: &'static core::ffi::CStr;
    /// The name and the number, if the line is one.
    fn key(line: &[u8]) -> Option<(&[u8], Option<u32>)>;
    unsafe fn fill(line: &[u8], out: *mut Self, b: &mut Buffer) -> Option<()>;
}

fn fields<const N: usize>(line: &[u8]) -> Option<[&[u8]; N]> {
    let mut f = [&b""[..]; N];
    let mut parts = line.splitn(N, |c| *c == b':');
    for (i, slot) in f.iter_mut().enumerate() {
        match parts.next() {
            Some(p) => *slot = p,
            // Two are needed, whatever is missing after them is empty.
            None if i >= 2 => break,
            None => return None,
        }
    }
    // The compatibility entries of NIS begin with these.
    if f[0].is_empty() || matches!(f[0][0], b'#' | b'+' | b'-') {
        return None;
    }
    Some(f)
}

fn id(s: &[u8]) -> Option<u32> {
    number(s).and_then(|n| u32::try_from(n).ok())
}

impl Entry for passwd {
    const FILE: &'static core::ffi::CStr = c"/etc/passwd";

    fn key(line: &[u8]) -> Option<(&[u8], Option<u32>)> {
        let f = fields::<7>(line)?;
        id(f[3])?;
        Some((f[0], Some(id(f[2])?)))
    }

    unsafe fn fill(line: &[u8], out: *mut Self, b: &mut Buffer) -> Option<()> {
        let f = fields::<7>(line)?;
        *out = Self {
            pw_name: b.string(f[0])?,
            pw_passwd: b.string(f[1])?,
            pw_uid: id(f[2])?,
            pw_gid: id(f[3])?,
            pw_gecos: b.string(f[4])?,
            pw_dir: b.string(f[5])?,
            pw_shell: b.string(f[6])?,
        };
        Some(())
    }
}

unsafe fn list(s: &[u8], b: &mut Buffer) -> Option<*mut *mut c_char> {
    let names = || {
        s.split(|c| *c == b',')
            .map(<[u8]>::trim_ascii)
            .filter(|n| !n.is_empty())
    };
    let l = b.aligned::<*mut c_char>(names().count() + 1)?;
    let mut i = 0;
    for n in names() {
        *l.add(i) = b.string(n)?;
        i += 1;
    }
    *l.add(i) = null_mut();
    Some(l)
}

impl Entry for group {
    const FILE: &'static core::ffi::CStr = c"/etc/group";

    fn key(line: &[u8]) -> Option<(&[u8], Option<u32>)> {
        let f = fields::<4>(line)?;
        Some((f[0], Some(id(f[2])?)))
    }

    unsafe fn fill(line: &[u8], out: *mut Self, b: &mut Buffer) -> Option<()> {
        let f = fields::<4>(line)?;
        *out = Self {
            gr_name: b.string(f[0])?,
            gr_passwd: b.string(f[1])?,
            gr_gid: id(f[2])?,
            gr_mem: list(f[3], b)?,
        };
        Some(())
    }
}

impl Entry for spwd {
    const FILE: &'static core::ffi::CStr = c"/etc/shadow";

    fn key(line: &[u8]) -> Option<(&[u8], Option<u32>)> {
        Some((fields::<9>(line)?[0], None))
    }

    unsafe fn fill(line: &[u8], out: *mut Self, b: &mut Buffer) -> Option<()> {
        let f = fields::<9>(line)?;
        let days = |s: &[u8]| number(s).map_or(-1, |n| n as c_long);
        *out = Self {
            sp_namp: b.string(f[0])?,
            sp_pwdp: b.string(f[1])?,
            sp_lstchg: days(f[2]),
            sp_min: days(f[3]),
            sp_max: days(f[4]),
            sp_warn: days(f[5]),
            sp_inact: days(f[6]),
            sp_expire: days(f[7]),
            sp_flag: number(f[8]).unwrap_or(u64::MAX),
        };
        Some(())
    }
}

impl Entry for Sgrp {
    const FILE: &'static core::ffi::CStr = c"/etc/gshadow";

    fn key(line: &[u8]) -> Option<(&[u8], Option<u32>)> {
        Some((fields::<4>(line)?[0], None))
    }

    unsafe fn fill(line: &[u8], out: *mut Self, b: &mut Buffer) -> Option<()> {
        let f = fields::<4>(line)?;
        *out = Self {
            name: b.string(f[0])?,
            password: b.string(f[1])?,
            administrators: list(f[2], b)?,
            members: list(f[3], b)?,
        };
        Some(())
    }
}

const MAX_FILE: usize = 64 << 20;

/// 0 and the entry, 0 and null if there is none, or what went wrong.
unsafe fn find<T: Entry>(
    out: *mut T,
    b: *mut c_char,
    len: usize,
    found: *mut *mut T,
    is: impl Fn(&[u8], Option<u32>) -> bool,
    module: impl FnOnce(&mut c_int) -> Option<c_int>,
) -> c_int {
    *found = null_mut();
    let before = get();
    let mut error = 0;
    match File::read(T::FILE.as_ptr(), MAX_FILE) {
        Some(file) => {
            for line in file.as_bytes().split(|c| *c == b'\n') {
                if !T::key(line).is_some_and(|(name, id)| is(name, id)) {
                    continue;
                }
                if T::fill(line, out, &mut Buffer::new(b, len)).is_none() {
                    set(ERANGE);
                    return ERANGE;
                }
                *found = out;
                set(before);
                return 0;
            }
        }
        // Whoever may not read the passwords shall not take that for an account without one.
        None if crate::calls::access(T::FILE.as_ptr(), libc::R_OK) < 0 && get() != ENOENT => {
            error = get()
        }
        None => {}
    }
    let mut e = 0;
    match module(&mut e) {
        Some(SUCCESS) => {
            *found = out;
            error = 0;
        }
        Some(TRY_AGAIN) => error = if e == 0 { libc::EAGAIN } else { e },
        _ => {}
    }
    set(if error == 0 { before } else { error });
    error
}

macro_rules! by_name {
    ($($name:ident $kind:ty, $module:ident;)*) => {$(
        #[no_mangle]
        pub unsafe extern "C" fn $name(name: *const c_char, out: *mut $kind, b: *mut c_char, len: usize, found: *mut *mut $kind) -> c_int {
            let wanted = bytes(name);
            find(out, b, len, found, |n, _| n == wanted, |e| {
                let f = $module();
                if f.is_null() {
                    return None;
                }
                Some(core::mem::transmute::<*const (), ByName<$kind>>(f)(name, out, b, len, e))
            })
        }
    )*};
}

by_name! {
    getpwnam_r passwd, module_getpwnam;
    getgrnam_r group, module_getgrnam;
    getspnam_r spwd, module_getspnam;
    getsgnam_r Sgrp, module_getsgnam;
}

macro_rules! by_id {
    ($($name:ident $kind:ty, $module:ident;)*) => {$(
        #[no_mangle]
        pub unsafe extern "C" fn $name(wanted: u32, out: *mut $kind, b: *mut c_char, len: usize, found: *mut *mut $kind) -> c_int {
            find(out, b, len, found, |_, id| id == Some(wanted), |e| {
                let f = $module();
                if f.is_null() {
                    return None;
                }
                Some(core::mem::transmute::<*const (), ById<$kind>>(f)(wanted, out, b, len, e))
            })
        }
    )*};
}

by_id! {
    getpwuid_r passwd, module_getpwuid;
    getgrgid_r group, module_getgrgid;
}

/// What the functions without `_r` return, until the next call.
struct Result<T> {
    entry: T,
    p: *mut c_char,
    len: usize,
}

impl<T> Result<T> {
    const fn new() -> Self {
        Self {
            // SAFETY: structures of numbers and pointers.
            entry: unsafe { core::mem::zeroed() },
            p: null_mut(),
            len: 0,
        }
    }

    /// Calls `f` with a buffer, and again with a larger one as long as that is too small.
    unsafe fn with(
        &mut self,
        mut f: impl FnMut(*mut T, *mut c_char, usize, *mut *mut T) -> c_int,
    ) -> *mut T {
        loop {
            if self.len > 0 {
                let mut found = null_mut();
                let e = f(&raw mut self.entry, self.p, self.len, &raw mut found);
                if e != ERANGE {
                    return found;
                }
            }
            let len = (self.len * 2).max(1024);
            let p = crate::malloc::realloc(self.p.cast(), len);
            if p.is_null() || len > MAX_FILE {
                set(ENOMEM);
                return null_mut();
            }
            (self.p, self.len) = (p.cast(), len);
        }
    }
}

static mut PASSWD: Result<passwd> = Result::new();
static mut GROUP: Result<group> = Result::new();
static mut SHADOW: Result<spwd> = Result::new();

#[no_mangle]
pub unsafe extern "C" fn getpwnam(name: *const c_char) -> *mut passwd {
    global(&raw mut PASSWD).with(|o, b, n, f| getpwnam_r(name, o, b, n, f))
}

#[no_mangle]
pub unsafe extern "C" fn getpwuid(uid: uid_t) -> *mut passwd {
    global(&raw mut PASSWD).with(|o, b, n, f| getpwuid_r(uid, o, b, n, f))
}

#[no_mangle]
pub unsafe extern "C" fn getgrnam(name: *const c_char) -> *mut group {
    global(&raw mut GROUP).with(|o, b, n, f| getgrnam_r(name, o, b, n, f))
}

#[no_mangle]
pub unsafe extern "C" fn getgrgid(gid: gid_t) -> *mut group {
    global(&raw mut GROUP).with(|o, b, n, f| getgrgid_r(gid, o, b, n, f))
}

#[no_mangle]
pub unsafe extern "C" fn getspnam(name: *const c_char) -> *mut spwd {
    global(&raw mut SHADOW).with(|o, b, n, f| getspnam_r(name, o, b, n, f))
}

/// A walk over all entries: the file, and then what the module has.
struct Walk {
    file: Option<File>,
    at: usize,
    in_module: bool,
}

impl Walk {
    const NEW: Self = Self {
        file: None,
        at: 0,
        in_module: false,
    };

    unsafe fn next<T: Entry>(
        &mut self,
        out: *mut T,
        b: *mut c_char,
        len: usize,
        found: *mut *mut T,
        first: *const (),
        next: *const (),
    ) -> c_int {
        *found = null_mut();
        if !self.in_module && self.file.is_none() {
            self.file = File::read(T::FILE.as_ptr(), MAX_FILE);
            self.at = 0;
        }
        if let Some(file) = &self.file {
            let all = file.as_bytes();
            while self.at < all.len() {
                let line = all[self.at..].split(|c| *c == b'\n').next().unwrap_or(b"");
                if T::key(line).is_some() {
                    if T::fill(line, out, &mut Buffer::new(b, len)).is_none() {
                        return ERANGE;
                    }
                    self.at += line.len() + 1;
                    *found = out;
                    return 0;
                }
                self.at += line.len() + 1;
            }
        }
        if next.is_null() {
            return ENOENT;
        }
        if !self.in_module {
            (self.file, self.in_module) = (None, true);
            core::mem::transmute::<*const (), unsafe extern "C" fn(c_int) -> c_int>(first)(1);
        }
        let mut e = 0;
        match core::mem::transmute::<*const (), Next<T>>(next)(out, b, len, &raw mut e) {
            SUCCESS => {
                *found = out;
                0
            }
            TRY_AGAIN if e == ERANGE => ERANGE,
            _ => ENOENT,
        }
    }

    unsafe fn reset(&mut self, end: *const ()) {
        if self.in_module && !end.is_null() {
            core::mem::transmute::<*const (), unsafe extern "C" fn() -> c_int>(end)();
        }
        *self = Self::NEW;
    }
}

static mut USERS: Walk = Walk::NEW;
static mut GROUPS: Walk = Walk::NEW;
static LOCK: Lock = Lock::new();

#[no_mangle]
pub unsafe extern "C" fn setpwent() {
    LOCK.lock();
    global(&raw mut USERS).reset(module_endpwent());
    LOCK.unlock();
}

#[no_mangle]
pub unsafe extern "C" fn endpwent() {
    setpwent();
}

#[no_mangle]
pub unsafe extern "C" fn setgrent() {
    LOCK.lock();
    global(&raw mut GROUPS).reset(module_endgrent());
    LOCK.unlock();
}

#[no_mangle]
pub unsafe extern "C" fn endgrent() {
    setgrent();
}

#[no_mangle]
pub unsafe extern "C" fn getpwent() -> *mut passwd {
    LOCK.lock();
    let r = global(&raw mut PASSWD).with(|o, b, n, f| {
        global(&raw mut USERS).next(o, b, n, f, module_setpwent(), module_getpwent())
    });
    LOCK.unlock();
    r
}

#[no_mangle]
pub unsafe extern "C" fn getgrent() -> *mut group {
    LOCK.lock();
    let r = global(&raw mut GROUP).with(|o, b, n, f| {
        global(&raw mut GROUPS).next(o, b, n, f, module_setgrent(), module_getgrent())
    });
    LOCK.unlock();
    r
}

type InitGroups = unsafe extern "C" fn(
    *const c_char,
    gid_t,
    *mut c_long,
    *mut c_long,
    *mut *mut gid_t,
    c_long,
    *mut c_int,
) -> c_int;

/// The groups that a user is in, `first` among them: an array of malloc() and its length.
unsafe fn groups_of(user: *const c_char, first: gid_t) -> Option<(*mut gid_t, usize)> {
    let name = bytes(user);
    let (mut start, mut room): (c_long, c_long) = (0, 32);
    let mut all = crate::malloc::malloc(room as usize * size_of::<gid_t>()).cast::<gid_t>();
    if all.is_null() {
        return None;
    }
    *all = first;
    start += 1;
    if let Some(file) = File::read(c"/etc/group".as_ptr(), MAX_FILE) {
        for line in file.as_bytes().split(|c| *c == b'\n') {
            let Some(f) = fields::<4>(line) else { continue };
            let Some(gid) = id(f[2]) else { continue };
            if name.is_empty()
                || gid == first
                || !f[3].split(|c| *c == b',').any(|m| m.trim_ascii() == name)
            {
                continue;
            }
            if start == room {
                let new =
                    crate::malloc::realloc(all.cast(), room as usize * 2 * size_of::<gid_t>())
                        .cast::<gid_t>();
                if new.is_null() {
                    crate::malloc::free(all.cast());
                    return None;
                }
                (all, room) = (new, room * 2);
            }
            *all.add(start as usize) = gid;
            start += 1;
        }
    }
    let f = module_initgroups();
    if !f.is_null() {
        let mut e = 0;
        core::mem::transmute::<*const (), InitGroups>(f)(
            user,
            first,
            &raw mut start,
            &raw mut room,
            &raw mut all,
            0,
            &raw mut e,
        );
    }
    // Both may name the same group.
    let mut n = 0_usize;
    for i in 0..start as usize {
        let gid = *all.add(i);
        if !(0..n).any(|k| *all.add(k) == gid) {
            *all.add(n) = gid;
            n += 1;
        }
    }
    Some((all, n))
}

#[no_mangle]
pub unsafe extern "C" fn getgrouplist(
    user: *const c_char,
    first: gid_t,
    out: *mut gid_t,
    n: *mut c_int,
) -> c_int {
    let Some((all, found)) = groups_of(user, first) else {
        return -1;
    };
    let room = usize::try_from(*n).unwrap_or(0);
    crate::mem::memcpy(out.cast(), all.cast(), found.min(room) * size_of::<gid_t>());
    crate::malloc::free(all.cast());
    *n = found as c_int;
    if found > room {
        -1
    } else {
        found as c_int
    }
}

#[no_mangle]
pub unsafe extern "C" fn initgroups(user: *const c_char, first: gid_t) -> c_int {
    let Some((all, n)) = groups_of(user, first) else {
        return fail(ENOMEM);
    };
    // The kernel takes no more than that.
    let mut n = n.min(65_536);
    let r = loop {
        let r = crate::calls::setgroups(n, all);
        if r < 0 && get() == EINVAL && n > 1 {
            n -= 1;
            continue;
        }
        break r;
    };
    crate::malloc::free(all.cast());
    r
}
