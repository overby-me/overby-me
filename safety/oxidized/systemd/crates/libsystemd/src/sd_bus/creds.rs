//! `bus-creds.c`

use std::ffi::{CStr, c_char, c_int};
use std::mem::offset_of;
use std::os::fd::AsRawFd;
use std::ptr;

pub(super) use ::sd_bus::bus_creds::*;
use sd_basic::audit_util::{
    audit_loginuid_from_pid, audit_session_from_pid, audit_session_is_valid,
};
use sd_basic::capability_util::cap_last_cap;
use sd_basic::cgroup_util::*;
use sd_basic::errno::{errno_is_privilege, errno_of};
use sd_basic::fd_util::borrow_fd;
use sd_basic::parse_util::parse_pid;
use sd_basic::pidref::{PidRef, pidref_set_pid, pidref_set_pidfd, pidref_verify};
use sd_basic::process_util::{get_process_exe, pid_get_comm, pid_is_unwaited, procfs_file};
use sd_basic::terminal_util::get_ctty;
use sd_basic::{Errno, Result};

use super::message::{sd_bus_message_ref, sd_bus_message_unref};
use super::types::*;
use super::util::*;
use crate::ffi::{IntoC, neg, strv};

const UID_INVALID: libc::uid_t = libc::uid_t::MAX;
const AUDIT_SESSION_INVALID: u32 = u32::MAX;

const CAP_INHERITABLE: usize = 0;
const CAP_PERMITTED: usize = 1;
const CAP_EFFECTIVE: usize = 2;
const CAP_BOUNDING: usize = 3;

impl sd_bus_creds {
    pub(super) const EMPTY: Self = Self {
        n_ref: 0,
        mask: 0,
        augmented: 0,
        uid: UID_INVALID,
        euid: UID_INVALID,
        suid: UID_INVALID,
        fsuid: UID_INVALID,
        gid: UID_INVALID,
        egid: UID_INVALID,
        sgid: UID_INVALID,
        fsgid: UID_INVALID,
        supplementary_gids: Vec::new(),
        ppid: 0,
        pid: 0,
        tid: 0,
        pidfd: -EBADF,
        comm: ptr::null_mut(),
        tid_comm: ptr::null_mut(),
        exe: ptr::null_mut(),
        cmdline: Vec::new(),
        cmdline_array: ptr::null_mut(),
        cgroup: ptr::null_mut(),
        session: ptr::null_mut(),
        unit: ptr::null_mut(),
        user_unit: ptr::null_mut(),
        slice: ptr::null_mut(),
        user_slice: ptr::null_mut(),
        tty: ptr::null_mut(),
        capability: None,
        audit_session_id: 0,
        audit_login_uid: UID_INVALID,
        label: ptr::null_mut(),
        unique_name: ptr::null_mut(),
        well_known_names: ptr::null_mut(),
        well_known_names_driver: false,
        well_known_names_local: false,
        cgroup_root: ptr::null_mut(),
        description: ptr::null_mut(),
        unescaped_description: ptr::null_mut(),
    };
}

/// For those that are part of a message. The strings that are not freed here belong to the message.
pub(super) unsafe fn bus_creds_done(c: *mut sd_bus_creds) {
    for p in [
        (*c).session,
        (*c).unit,
        (*c).user_unit,
        (*c).slice,
        (*c).user_slice,
        (*c).unescaped_description,
        (*c).tty,
    ] {
        free(p);
    }
    strv_free((*c).cmdline_array);
    sd_basic::fd_util::safe_close((*c).pidfd);
}

/// The message that these are a part of.
unsafe fn message_of(c: *mut sd_bus_creds) -> *mut sd_bus_message {
    c.byte_sub(offset_of!(sd_bus_message, creds)).cast()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_creds_ref(c: *mut sd_bus_creds) -> *mut sd_bus_creds {
    if c.is_null() {
        return c;
    }
    if (*c).n_ref > 0 {
        (*c).n_ref += 1;
    } else {
        sd_bus_message_ref(message_of(c));
    }
    c
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_creds_unref(c: *mut sd_bus_creds) -> *mut sd_bus_creds {
    if c.is_null() {
        return c;
    }
    if (*c).n_ref == 0 {
        sd_bus_message_unref(message_of(c));
        return ptr::null_mut();
    }
    (*c).n_ref -= 1;
    if (*c).n_ref == 0 {
        for p in [
            (*c).comm,
            (*c).tid_comm,
            (*c).exe,
            (*c).cgroup,
            (*c).label,
            (*c).unique_name,
            (*c).cgroup_root,
            (*c).description,
        ] {
            free(p);
        }
        strv_free((*c).well_known_names);
        bus_creds_done(c);
        drop(Box::from_raw(c));
    }
    ptr::null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_creds_get_mask(c: *const sd_bus_creds) -> u64 {
    assert_return!(!c.is_null(), 0);
    (*c).mask
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_creds_get_augmented_mask(c: *const sd_bus_creds) -> u64 {
    assert_return!(!c.is_null(), 0);
    (*c).augmented
}

pub(super) fn bus_creds_new() -> *mut sd_bus_creds {
    Box::into_raw(Box::new(sd_bus_creds {
        n_ref: 1,
        ..sd_bus_creds::EMPTY
    }))
}

unsafe fn bus_creds_new_from_pidref(
    ret: *mut *mut sd_bus_creds,
    pidref: Result<PidRef>,
    mask: u64,
) -> c_int {
    let mut c = Owned(bus_creds_new());
    let r = pidref.and_then(|pidref| {
        creds_add_more(c.0, mask | SD_BUS_CREDS_AUGMENT, Some(&pidref), 0)?;
        pidref_verify(&pidref)
    });
    if let Err(e) = r {
        return neg(e);
    }
    *ret = c.take();
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_creds_new_from_pid(
    ret: *mut *mut sd_bus_creds,
    pid: libc::pid_t,
    mask: u64,
) -> c_int {
    assert_return!(pid >= 0, -EINVAL);
    assert_return!(mask <= SD_BUS_CREDS_ALL, -EOPNOTSUPP);
    assert_return!(!ret.is_null(), -EINVAL);
    bus_creds_new_from_pidref(ret, pidref_set_pid(pid), mask)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_creds_new_from_pidfd(
    ret: *mut *mut sd_bus_creds,
    pidfd: c_int,
    mask: u64,
) -> c_int {
    assert_return!(mask <= SD_BUS_CREDS_ALL, -EOPNOTSUPP);
    assert_return!(!ret.is_null(), -EINVAL);
    assert_return!(pidfd >= 0, -EBADF);
    bus_creds_new_from_pidref(ret, pidref_set_pidfd(borrow_fd(pidfd)), mask)
}

/// `ENODATA` if it is not known, and a value that says that there is none is `ENXIO`.
macro_rules! getters {
    ($($name:ident $mask:ident $t:ty = $get:expr;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(c: *mut sd_bus_creds, ret: *mut $t) -> c_int {
            assert_return!(!c.is_null(), -EINVAL);
            assert_return!(!ret.is_null(), -EINVAL);
            if (*c).mask & $mask == 0 {
                return -ENODATA;
            }
            let get: unsafe fn(*mut sd_bus_creds) -> Option<$t> = $get;
            match get(c) {
                Some(value) => {
                    *ret = value;
                    0
                }
                None => -ENXIO,
            }
        }
    )*};
}

/// NULL is `None`.
fn string(s: *mut c_char) -> Option<*const c_char> {
    (!s.is_null()).then_some(s.cast_const())
}

getters! {
    sd_bus_creds_get_uid SD_BUS_CREDS_UID libc::uid_t = |c| Some((*c).uid);
    sd_bus_creds_get_euid SD_BUS_CREDS_EUID libc::uid_t = |c| Some((*c).euid);
    sd_bus_creds_get_suid SD_BUS_CREDS_SUID libc::uid_t = |c| Some((*c).suid);
    sd_bus_creds_get_fsuid SD_BUS_CREDS_FSUID libc::uid_t = |c| Some((*c).fsuid);
    sd_bus_creds_get_gid SD_BUS_CREDS_GID libc::gid_t = |c| Some((*c).gid);
    sd_bus_creds_get_egid SD_BUS_CREDS_EGID libc::gid_t = |c| Some((*c).egid);
    sd_bus_creds_get_sgid SD_BUS_CREDS_SGID libc::gid_t = |c| Some((*c).sgid);
    sd_bus_creds_get_fsgid SD_BUS_CREDS_FSGID libc::gid_t = |c| Some((*c).fsgid);
    sd_bus_creds_get_pid SD_BUS_CREDS_PID libc::pid_t = |c| Some((*c).pid);
    // Only PID 1 has no parent.
    sd_bus_creds_get_ppid SD_BUS_CREDS_PPID libc::pid_t = |c| Some((*c).ppid).filter(|p| *p != 0);
    sd_bus_creds_get_tid SD_BUS_CREDS_TID libc::pid_t = |c| Some((*c).tid);
    sd_bus_creds_get_selinux_context SD_BUS_CREDS_SELINUX_CONTEXT *const c_char = |c| string((*c).label);
    sd_bus_creds_get_comm SD_BUS_CREDS_COMM *const c_char = |c| string((*c).comm);
    sd_bus_creds_get_tid_comm SD_BUS_CREDS_TID_COMM *const c_char = |c| string((*c).tid_comm);
    sd_bus_creds_get_exe SD_BUS_CREDS_EXE *const c_char = |c| string((*c).exe);
    sd_bus_creds_get_cgroup SD_BUS_CREDS_CGROUP *const c_char = |c| string((*c).cgroup);
    sd_bus_creds_get_tty SD_BUS_CREDS_TTY *const c_char = |c| string((*c).tty);
    sd_bus_creds_get_unique_name SD_BUS_CREDS_UNIQUE_NAME *const c_char = |c| Some((*c).unique_name);
    sd_bus_creds_get_audit_session_id SD_BUS_CREDS_AUDIT_SESSION_ID u32 =
        |c| Some((*c).audit_session_id).filter(|id| audit_session_is_valid(*id));
    sd_bus_creds_get_audit_login_uid SD_BUS_CREDS_AUDIT_LOGIN_UID libc::uid_t =
        |c| Some((*c).audit_login_uid).filter(|uid| *uid != UID_INVALID && *uid != 0xFFFF);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_creds_get_supplementary_gids(
    c: *mut sd_bus_creds,
    ret: *mut *const libc::gid_t,
) -> c_int {
    assert_return!(!c.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    if (*c).mask & SD_BUS_CREDS_SUPPLEMENTARY_GIDS == 0 {
        return -ENODATA;
    }
    let gids = &(*c).supplementary_gids;
    *ret = if gids.is_empty() {
        ptr::null()
    } else {
        gids.as_ptr()
    };
    gids.len() as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_creds_get_pidfd_dup(
    c: *mut sd_bus_creds,
    ret: *mut c_int,
) -> c_int {
    assert_return!(!c.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    if (*c).mask & SD_BUS_CREDS_PIDFD == 0 {
        return -ENODATA;
    }
    let copy = libc::fcntl((*c).pidfd, libc::F_DUPFD_CLOEXEC, 3);
    if copy < 0 {
        return -errno();
    }
    *ret = copy;
    0
}

/// The control group, relative to where the init system has its root, since this may be a container.
unsafe fn shifted_cgroup<'a>(c: *mut sd_bus_creds) -> Result<&'a str> {
    let root = (!(*c).cgroup_root.is_null()).then(|| text((*c).cgroup_root));
    cg_shift_path(text((*c).cgroup), root)
}

macro_rules! cgroup_getters {
    ($($name:ident $mask:ident $field:ident $get:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(c: *mut sd_bus_creds, ret: *mut *const c_char) -> c_int {
            assert_return!(!c.is_null(), -EINVAL);
            assert_return!(!ret.is_null(), -EINVAL);
            if (*c).mask & $mask == 0 {
                return -ENODATA;
            }
            if (*c).$field.is_null() {
                match shifted_cgroup(c).and_then($get) {
                    Ok(s) => (*c).$field = to_c(s),
                    Err(e) => return neg(e),
                }
                if (*c).$field.is_null() {
                    return -ENOMEM;
                }
            }
            *ret = (*c).$field;
            0
        }
    )*};
}

cgroup_getters! {
    sd_bus_creds_get_unit SD_BUS_CREDS_UNIT unit cg_path_get_unit;
    sd_bus_creds_get_user_unit SD_BUS_CREDS_USER_UNIT user_unit cg_path_get_user_unit;
    sd_bus_creds_get_slice SD_BUS_CREDS_SLICE slice cg_path_get_slice;
    sd_bus_creds_get_user_slice SD_BUS_CREDS_USER_SLICE user_slice cg_path_get_user_slice;
    sd_bus_creds_get_session SD_BUS_CREDS_SESSION session cg_path_get_session;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_creds_get_owner_uid(
    c: *mut sd_bus_creds,
    ret: *mut libc::uid_t,
) -> c_int {
    assert_return!(!c.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    if (*c).mask & SD_BUS_CREDS_OWNER_UID == 0 {
        return -ENODATA;
    }
    shifted_cgroup(c)
        .and_then(cg_path_get_owner_uid)
        .map(|uid| *ret = uid)
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_creds_get_cmdline(
    c: *mut sd_bus_creds,
    ret: *mut *mut *mut c_char,
) -> c_int {
    assert_return!(!c.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    if (*c).mask & SD_BUS_CREDS_CMDLINE == 0 {
        return -ENODATA;
    }
    if (*c).cmdline.is_empty() {
        return -ENXIO;
    }
    if (*c).cmdline_array.is_null() {
        let cmdline = &(*c).cmdline;
        let cmdline = cmdline.strip_suffix(&[0]).unwrap_or(cmdline);
        let arguments: Vec<_> = cmdline.split(|b| *b == 0).collect();
        match strv(&arguments) {
            Ok(l) => (*c).cmdline_array = l,
            Err(e) => return neg(e),
        }
    }
    *ret = (*c).cmdline_array;
    0
}

/// A list with one name that is never freed.
struct Constant([*const c_char; 2]);

// SAFETY: nobody can write to it.
unsafe impl Sync for Constant {}

const fn one_name(name: &'static CStr) -> Constant {
    Constant([name.as_ptr(), ptr::null()])
}

static DRIVER_NAMES: Constant = one_name(c"org.freedesktop.DBus");
static LOCAL_NAMES: Constant = one_name(c"org.freedesktop.DBus.Local");

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_creds_get_well_known_names(
    c: *mut sd_bus_creds,
    ret: *mut *mut *mut c_char,
) -> c_int {
    assert_return!(!c.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    if (*c).mask & SD_BUS_CREDS_WELL_KNOWN_NAMES == 0 {
        return -ENODATA;
    }
    *ret = if (*c).well_known_names_driver {
        DRIVER_NAMES.0.as_ptr().cast_mut().cast()
    } else if (*c).well_known_names_local {
        LOCAL_NAMES.0.as_ptr().cast_mut().cast()
    } else {
        (*c).well_known_names
    };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_bus_creds_get_description(
    c: *mut sd_bus_creds,
    ret: *mut *const c_char,
) -> c_int {
    assert_return!(!c.is_null(), -EINVAL);
    assert_return!(!ret.is_null(), -EINVAL);
    if (*c).mask & SD_BUS_CREDS_DESCRIPTION == 0 {
        return -ENODATA;
    }
    if (*c).unescaped_description.is_null() {
        (*c).unescaped_description = to_c(label_unescape(cs((*c).description)));
        if (*c).unescaped_description.is_null() {
            return -ENOMEM;
        }
    }
    *ret = (*c).unescaped_description;
    0
}

macro_rules! capabilities {
    ($($name:ident $mask:ident $set:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(c: *mut sd_bus_creds, capability: c_int) -> c_int {
            assert_return!(!c.is_null(), -EINVAL);
            assert_return!(capability >= 0, -EINVAL);
            if (*c).mask & $mask == 0 {
                return -ENODATA;
            }
            let capability = capability.cast_unsigned();
            (capability <= cap_last_cap()
                && (*c).capability.is_some_and(|sets| sets[$set] >> capability & 1 != 0))
            .into()
        }
    )*};
}

capabilities! {
    sd_bus_creds_has_effective_cap SD_BUS_CREDS_EFFECTIVE_CAPS CAP_EFFECTIVE;
    sd_bus_creds_has_permitted_cap SD_BUS_CREDS_PERMITTED_CAPS CAP_PERMITTED;
    sd_bus_creds_has_inheritable_cap SD_BUS_CREDS_INHERITABLE_CAPS CAP_INHERITABLE;
    sd_bus_creds_has_bounding_cap SD_BUS_CREDS_BOUNDING_CAPS CAP_BOUNDING;
}

const UIDS: [u64; 4] = [
    SD_BUS_CREDS_UID,
    SD_BUS_CREDS_EUID,
    SD_BUS_CREDS_SUID,
    SD_BUS_CREDS_FSUID,
];
const GIDS: [u64; 4] = [
    SD_BUS_CREDS_GID,
    SD_BUS_CREDS_EGID,
    SD_BUS_CREDS_SGID,
    SD_BUS_CREDS_FSGID,
];
const CAPS: [(&str, u64, usize); 4] = [
    ("CapEff", SD_BUS_CREDS_EFFECTIVE_CAPS, CAP_EFFECTIVE),
    ("CapPrm", SD_BUS_CREDS_PERMITTED_CAPS, CAP_PERMITTED),
    ("CapInh", SD_BUS_CREDS_INHERITABLE_CAPS, CAP_INHERITABLE),
    ("CapBnd", SD_BUS_CREDS_BOUNDING_CAPS, CAP_BOUNDING),
];
const FROM_STATUS: u64 = SD_BUS_CREDS_PPID
    | SD_BUS_CREDS_SUPPLEMENTARY_GIDS
    | UIDS[0]
    | UIDS[1]
    | UIDS[2]
    | UIDS[3]
    | GIDS[0]
    | GIDS[1]
    | GIDS[2]
    | GIDS[3]
    | CAPS[0].1
    | CAPS[1].1
    | CAPS[2].1
    | CAPS[3].1;
const FROM_CGROUP: u64 = SD_BUS_CREDS_CGROUP
    | SD_BUS_CREDS_UNIT
    | SD_BUS_CREDS_USER_UNIT
    | SD_BUS_CREDS_SLICE
    | SD_BUS_CREDS_USER_SLICE
    | SD_BUS_CREDS_SESSION
    | SD_BUS_CREDS_OWNER_UID;

fn numbers(value: &str) -> Result<Vec<u32>> {
    value
        .split_ascii_whitespace()
        // In C these are `unsigned long`.
        .map(|n| n.parse::<u64>().map(|n| n as u32).ok().ok_or(Errno::EIO))
        .collect()
}

unsafe fn parse_status(c: *mut sd_bus_creds, missing: u64, status: &str) -> Result {
    let c = &mut *c;
    for (key, value) in status.lines().filter_map(|l| l.split_once(':')) {
        let value = value.trim_ascii();
        match key {
            "PPid" if missing & SD_BUS_CREDS_PPID != 0 => {
                // That of PID 1 is 0, which is no valid PID.
                c.ppid = if value == "0" { 0 } else { parse_pid(value)? };
                c.mask |= SD_BUS_CREDS_PPID;
            }
            "Uid" | "Gid" => {
                let (bits, to) = if key == "Uid" {
                    (UIDS, [&mut c.uid, &mut c.euid, &mut c.suid, &mut c.fsuid])
                } else {
                    (GIDS, [&mut c.gid, &mut c.egid, &mut c.sgid, &mut c.fsgid])
                };
                if bits.iter().all(|bit| missing & bit == 0) {
                    continue;
                }
                let ids = numbers(value)?;
                if ids.len() < bits.len() {
                    return Err(Errno::EIO);
                }
                for ((bit, to), id) in bits.into_iter().zip(to).zip(ids) {
                    if missing & bit != 0 {
                        *to = id;
                        c.mask |= bit;
                    }
                }
            }
            "Groups" if missing & SD_BUS_CREDS_SUPPLEMENTARY_GIDS != 0 => {
                c.supplementary_gids.extend(numbers(value)?);
                c.mask |= SD_BUS_CREDS_SUPPLEMENTARY_GIDS;
            }
            _ => {
                if let Some((_, bit, set)) = CAPS.iter().find(|(name, ..)| *name == key)
                    && missing & bit != 0
                {
                    let caps = u64::from_str_radix(value, 16).ok().ok_or(Errno::EINVAL)?;
                    c.capability.get_or_insert_default()[*set] = caps;
                    c.mask |= bit;
                }
            }
        }
    }
    Ok(())
}

/// `None` for what we may not read. `ignore` is for more that is no reason to fail.
fn readable<T>(r: Result<T>, ignore: &[Errno]) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if errno_is_privilege(e) || ignore.contains(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

fn read_proc(path: &str) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| match errno_of(&e) {
        Errno::ENOENT => Errno::ESRCH,
        e => e,
    })
}

/// `read_one_line_file()`
fn first_line(contents: &[u8]) -> *mut c_char {
    to_c(
        contents
            .split(|c| *c == b'\n' || *c == 0)
            .next()
            .unwrap_or_default(),
    )
}

/// Fills what is missing of `mask` from `/proc`, if the mask says that this is wanted. The process is the one given here, or else the one
/// that is known already.
pub(super) unsafe fn bus_creds_add_more(
    c: *mut sd_bus_creds,
    mask: u64,
    pidref: Option<&PidRef>,
    tid: libc::pid_t,
) -> c_int {
    creds_add_more(c, mask, pidref, tid).into_c()
}

unsafe fn creds_add_more(
    c: *mut sd_bus_creds,
    mask: u64,
    pidref: Option<&PidRef>,
    mut tid: libc::pid_t,
) -> Result {
    if mask & SD_BUS_CREDS_AUGMENT == 0 {
        return Ok(());
    }
    let own;
    let pidref = if let Some(pidref) = pidref.filter(|p| p.pid > 0) {
        if (*c).mask & SD_BUS_CREDS_PID != 0 && (*c).pid != pidref.pid {
            return Err(Errno::EBUSY);
        }
        (*c).pid = pidref.pid;
        (*c).mask |= SD_BUS_CREDS_PID;
        pidref
    } else if (*c).mask & SD_BUS_CREDS_PIDFD != 0 {
        own = pidref_set_pidfd(borrow_fd((*c).pidfd))?;
        &own
    } else if (*c).mask & SD_BUS_CREDS_PID != 0 {
        own = pidref_set_pid((*c).pid)?;
        &own
    } else {
        return Ok(());
    };
    if tid <= 0 && (*c).mask & SD_BUS_CREDS_TID != 0 {
        tid = (*c).tid;
    }

    let missing = mask
        & !((*c).mask
            | SD_BUS_CREDS_PID
            | SD_BUS_CREDS_TID
            | SD_BUS_CREDS_UNIQUE_NAME
            | SD_BUS_CREDS_WELL_KNOWN_NAMES
            | SD_BUS_CREDS_DESCRIPTION
            | SD_BUS_CREDS_AUGMENT);
    if missing == 0 {
        return Ok(());
    }
    if tid > 0 {
        (*c).tid = tid;
        (*c).mask |= SD_BUS_CREDS_TID;
    }
    if missing & SD_BUS_CREDS_PIDFD != 0
        && let Some(fd) = &pidref.fd
    {
        (*c).pidfd = Errno::result(libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3))?;
        (*c).mask |= SD_BUS_CREDS_PIDFD;
    }
    if missing & FROM_STATUS != 0
        && let Some(status) = readable(read_proc(&procfs_file(pidref.pid, "status")), &[])?
    {
        parse_status(c, missing, &String::from_utf8_lossy(&status))?;
    }

    add_names(c, missing, pidref.pid, tid)?;
    add_cgroup_and_audit(c, missing, pidref)?;

    if missing & SD_BUS_CREDS_TTY != 0 {
        match get_ctty(pidref.pid) {
            Ok((_, tty)) => {
                (*c).tty = to_c(tty);
                (*c).mask |= SD_BUS_CREDS_TTY;
            }
            // It has none.
            Err(Errno::ENXIO) => (*c).mask |= SD_BUS_CREDS_TTY,
            Err(Errno::EPERM | Errno::EACCES | Errno::ENOENT) => {}
            Err(e) => return Err(e),
        }
    }

    // Was all of this about the process that we were asked for?
    pidref_verify(pidref)?;
    if tid > 0 && tid != pidref.pid && pid_is_unwaited(tid) == Ok(false) {
        return Err(Errno::ESRCH);
    }
    (*c).augmented = missing & (*c).mask;
    Ok(())
}

unsafe fn add_names(
    c: *mut sd_bus_creds,
    missing: u64,
    pid: libc::pid_t,
    tid: libc::pid_t,
) -> Result {
    if missing & SD_BUS_CREDS_SELINUX_CONTEXT != 0
        && let Some(label) = readable(
            read_proc(&procfs_file(pid, "attr/current")),
            // Without a security module there is no such file, or nothing can be read.
            &[Errno::ESRCH, Errno::EINVAL],
        )?
    {
        (*c).label = first_line(&label);
        (*c).mask |= SD_BUS_CREDS_SELINUX_CONTEXT;
    }
    if missing & SD_BUS_CREDS_COMM != 0
        && let Some(comm) = readable(pid_get_comm(pid), &[])?
    {
        (*c).comm = to_c(comm);
        (*c).mask |= SD_BUS_CREDS_COMM;
    }
    if missing & SD_BUS_CREDS_EXE != 0 {
        // This is what a kernel thread gives. If instead the process is gone, a later step will notice.
        let exe = match get_process_exe(pid) {
            Err(Errno::ESRCH) => Some(None),
            r => readable(r, &[])?.map(Some),
        };
        if let Some(exe) = exe {
            (*c).exe = exe.map_or(ptr::null_mut(), to_c);
            (*c).mask |= SD_BUS_CREDS_EXE;
        }
    }
    if missing & SD_BUS_CREDS_CMDLINE != 0
        && let Some(cmdline) = readable(read_proc(&procfs_file(pid, "cmdline")), &[])?
    {
        (*c).cmdline = cmdline;
        (*c).mask |= SD_BUS_CREDS_CMDLINE;
    }
    if tid > 0
        && missing & SD_BUS_CREDS_TID_COMM != 0
        && let Some(comm) = readable(read_proc(&format!("/proc/{pid}/task/{tid}/comm")), &[])?
    {
        (*c).tid_comm = first_line(&comm);
        (*c).mask |= SD_BUS_CREDS_TID_COMM;
    }
    Ok(())
}

unsafe fn add_cgroup_and_audit(c: *mut sd_bus_creds, missing: u64, pidref: &PidRef) -> Result {
    if missing & FROM_CGROUP != 0 {
        if (*c).cgroup.is_null()
            && let Some(cgroup) = readable(cg_pid_get_path(pidref.pid), &[])?
        {
            // In sd-basic the root is the empty string.
            (*c).cgroup = to_c(if cgroup.is_empty() { "/" } else { &cgroup });
        }
        if (*c).cgroup_root.is_null() {
            (*c).cgroup_root = to_c(cg_get_root_path()?);
        }
        if !(*c).cgroup.is_null() {
            (*c).mask |= missing & FROM_CGROUP;
        }
    }

    // Without an audit subsystem there are none.
    let audit = |r: Result<u32>, none: u32| match r {
        Err(Errno::ENODATA) => Ok(Some(none)),
        r => readable(r, &[Errno::EOPNOTSUPP, Errno::ENOENT]),
    };
    if missing & SD_BUS_CREDS_AUDIT_SESSION_ID != 0
        && let Some(id) = audit(audit_session_from_pid(pidref), AUDIT_SESSION_INVALID)?
    {
        (*c).audit_session_id = id;
        (*c).mask |= SD_BUS_CREDS_AUDIT_SESSION_ID;
    }
    if missing & SD_BUS_CREDS_AUDIT_LOGIN_UID != 0
        && let Some(uid) = audit(audit_loginuid_from_pid(pidref), UID_INVALID)?
    {
        (*c).audit_login_uid = uid;
        (*c).mask |= SD_BUS_CREDS_AUDIT_LOGIN_UID;
    }
    Ok(())
}
