//! `src/shared/user-record-nss.c`: records from what NSS knows about users and groups.

use std::ffi::{CStr, CString};

use libc::{gid_t, uid_t};
use sd_basic::errno::errno_is_privilege;
use sd_basic::libcrypt_util::looks_like_hashed_password;
use sd_basic::time::{USEC_PER_DAY, Usec};
use sd_basic::user_util::{
    Group, GroupShadow, Passwd, Shadow, ValidUserFlags, getgrgid_malloc, getgrnam_malloc,
    getpwnam_malloc, getpwuid_malloc, mangle_gecos, valid_gecos, valid_user_group_name,
};
use sd_basic::{Errno, Result, log_debug_errno};
use sd_varlink::json::Builder;

use crate::group_record::GroupRecord;
use crate::user_record::{UserRecord, UserRecordMask, strv_extend_strv};

/// The replacement character is what the conversion to `String` made of invalid bytes.
fn utf8_only(s: &str) -> Option<&str> {
    (!s.contains(char::REPLACEMENT_CHARACTER)).then_some(s)
}

fn utf8_only_non_empty(s: &str) -> Option<String> {
    utf8_only(s).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn utf8_only_strv(l: &[String]) -> impl Iterator<Item = String> + '_ {
    l.iter().filter_map(|s| utf8_only(s)).map(str::to_owned)
}

/// "x" and "*" stand for no password, and garbage is none either.
fn hashed_password(passwd: &str) -> Vec<String> {
    utf8_only(passwd)
        .filter(|p| looks_like_hashed_password(p))
        .map(str::to_owned)
        .into_iter()
        .collect()
}

fn nss_valid_alias(name: &str, alias_name: Option<&str>) -> Vec<String> {
    alias_name
        .filter(|a| !a.is_empty() && *a != name && valid_user_group_name(a, ValidUserFlags::RELAX))
        .map(str::to_owned)
        .into_iter()
        .collect()
}

/// Days as microseconds, or "not set" for what is not positive or too much.
fn days(d: i64) -> Usec {
    match u64::try_from(d) {
        Ok(d) if d > 0 && d <= (u64::MAX - 1) / USEC_PER_DAY => d * USEC_PER_DAY,
        _ => u64::MAX,
    }
}

pub fn nss_passwd_to_user_record(
    pwd: &Passwd,
    spwd: Option<&Shadow>,
    alias_name: Option<&str>,
) -> Result<UserRecord> {
    if pwd.name.is_empty() || spwd.is_some_and(|s| s.name != pwd.name) {
        return Err(Errno::EINVAL);
    }

    let mut hr = UserRecord::new();
    hr.user_name = Some(pwd.name.clone());
    hr.aliases = nss_valid_alias(&pwd.name, alias_name);

    // Some NSS modules have ":" or newlines in there, which /etc/passwd cannot. glibc mangles that
    // as well.
    hr.real_name = if pwd.gecos.is_empty() || pwd.gecos == pwd.name {
        None
    } else if valid_gecos(&pwd.gecos) {
        Some(pwd.gecos.clone())
    } else {
        Some(mangle_gecos(&pwd.gecos))
    };
    hr.home_directory = utf8_only_non_empty(&pwd.dir);
    hr.shell = utf8_only_non_empty(&pwd.shell);
    hr.uid = pwd.uid;
    hr.gid = pwd.gid;

    if let Some(s) = spwd {
        hr.hashed_password = hashed_password(&s.passwd);
        // shadow-utils locks whole accounts with "chage -E 0" (or 1, depending on the manual page).
        hr.locked = (s.expire >= 0).then_some(s.expire <= 1);
        if s.expire > 1 && (s.expire as u64) < (u64::MAX - 1) / USEC_PER_DAY {
            hr.not_after_usec = days(s.expire);
        }
        hr.password_change_now = (s.lstchg >= 0).then_some(s.lstchg == 0);
        hr.last_password_change_usec = days(s.lstchg);
        hr.password_change_min_usec = days(s.min);
        hr.password_change_max_usec = days(s.max);
        hr.password_change_warn_usec = days(s.warn);
        hr.password_change_inactive_usec = days(s.inact);
    }

    let mut b = Builder::new()
        .string("userName", pwd.name.as_str())
        .strv_non_empty("aliases", &hr.aliases)
        .unsigned("uid", hr.uid)
        .unsigned("gid", hr.gid());
    for (name, value) in [
        ("realName", &hr.real_name),
        ("homeDirectory", &hr.home_directory),
        ("shell", &hr.shell),
    ] {
        if let Some(value) = value {
            b = b.string(name, value.as_str());
        }
    }
    if !hr.hashed_password.is_empty() {
        b = b.pair(
            "privileged",
            Builder::new().strv("hashedPassword", &hr.hashed_password),
        );
    }
    hr.json = b
        .tristate_non_null("locked", hr.locked)
        .unsigned_not_equal("notAfterUSec", hr.not_after_usec, u64::MAX)
        .tristate_non_null("passwordChangeNow", hr.password_change_now)
        .unsigned_not_equal(
            "lastPasswordChangeUSec",
            hr.last_password_change_usec,
            u64::MAX,
        )
        .unsigned_not_equal(
            "passwordChangeMinUSec",
            hr.password_change_min_usec,
            u64::MAX,
        )
        .unsigned_not_equal(
            "passwordChangeMaxUSec",
            hr.password_change_max_usec,
            u64::MAX,
        )
        .unsigned_not_equal(
            "passwordChangeWarnUSec",
            hr.password_change_warn_usec,
            u64::MAX,
        )
        .unsigned_not_equal(
            "passwordChangeInactiveUSec",
            hr.password_change_inactive_usec,
            u64::MAX,
        )
        .build();

    hr.mask = UserRecordMask::REGULAR;
    hr.mask
        .set(UserRecordMask::PRIVILEGED, !hr.hashed_password.is_empty());
    Ok(hr)
}

/// Calls `getspnam_r()` or the like with a buffer that grows until the entry fits.
fn shadow_entry<R, T>(
    name: &str,
    call: impl Fn(*const libc::c_char, *mut R, *mut libc::c_char, usize, *mut *mut R) -> libc::c_int,
    convert: impl Fn(&R) -> T,
) -> Result<T> {
    let name = CString::new(name).map_err(|_nul| Errno::EINVAL)?;
    let mut size: usize = 4096;
    loop {
        let mut record = std::mem::MaybeUninit::<R>::zeroed();
        let mut buf: Vec<libc::c_char> = vec![0; size];
        let mut result = std::ptr::null_mut();
        match call(
            name.as_ptr(),
            record.as_mut_ptr(),
            buf.as_mut_ptr(),
            size,
            &raw mut result,
        ) {
            0 if result.is_null() => return Err(Errno::ESRCH),
            // SAFETY: the call succeeded, so this points to the entry, whose strings are in `buf`.
            0 => return Ok(convert(unsafe { &*result })),
            libc::ERANGE => size = size.checked_mul(2).ok_or(Errno::ERANGE)?,
            e if e < 0 => return Err(Errno::EIO),
            e => return Err(Errno::from_raw(e)),
        }
    }
}

/// # Safety
/// The pointer is NULL or a string.
unsafe fn text(p: *const libc::c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: up to the caller.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// # Safety
/// The pointer is NULL or an array of strings with a NULL at its end.
unsafe fn text_list(mut p: *mut *mut libc::c_char) -> Vec<String> {
    let mut l = Vec::new();
    while !p.is_null() {
        // SAFETY: at most at the NULL that ends the array, where this stops.
        let s = unsafe { *p };
        if s.is_null() {
            break;
        }
        // SAFETY: the caller promises strings.
        l.push(unsafe { text(s) });
        // SAFETY: there is at least the NULL after an entry.
        p = unsafe { p.add(1) };
    }
    l
}

pub fn nss_spwd_for_passwd(pwd: &Passwd) -> Result<Shadow> {
    shadow_entry(
        &pwd.name,
        // SAFETY: the pointers are valid for the call, and the size is that of the buffer.
        |name, record, buf, size, result| unsafe {
            libc::getspnam_r(name, record, buf, size, result)
        },
        |s: &libc::spwd| Shadow {
            // SAFETY: a string of the entry, which is valid while this runs.
            name: unsafe { text(s.sp_namp) },
            // SAFETY: the same.
            passwd: unsafe { text(s.sp_pwdp) },
            lstchg: s.sp_lstchg,
            min: s.sp_min,
            max: s.sp_max,
            warn: s.sp_warn,
            inact: s.sp_inact,
            expire: s.sp_expire,
            flag: s.sp_flag as i64,
        },
    )
}

/// `struct sgrp`, which the libc crate does not have.
#[repr(C)]
struct Sgrp {
    sg_namp: *mut libc::c_char,
    sg_passwd: *mut libc::c_char,
    sg_adm: *mut *mut libc::c_char,
    sg_mem: *mut *mut libc::c_char,
}

unsafe extern "C" {
    fn getsgnam_r(
        name: *const libc::c_char,
        result_buf: *mut Sgrp,
        buffer: *mut libc::c_char,
        buflen: libc::size_t,
        result: *mut *mut Sgrp,
    ) -> libc::c_int;
}

pub fn nss_sgrp_for_group(grp: &Group) -> Result<GroupShadow> {
    shadow_entry(
        &grp.name,
        // SAFETY: the pointers are valid for the call, and the size is that of the buffer.
        |name, record, buf, size, result| unsafe { getsgnam_r(name, record, buf, size, result) },
        |s: &Sgrp| GroupShadow {
            // SAFETY: a string of the entry, which is valid while this runs.
            name: unsafe { text(s.sg_namp) },
            // SAFETY: the same.
            passwd: unsafe { text(s.sg_passwd) },
            // SAFETY: a list of strings that ends with NULL, valid as long.
            adm: unsafe { text_list(s.sg_adm) },
            // SAFETY: the same.
            mem: unsafe { text_list(s.sg_mem) },
        },
    )
}

/// The shadow entry if wanted, and whether the record is incomplete without it.
fn with_shadow_entry<T>(
    wanted: bool,
    what: std::fmt::Arguments<'_>,
    get: impl FnOnce() -> Result<T>,
) -> (Option<T>, bool) {
    if !wanted {
        return (None, true);
    }
    match get() {
        Ok(s) => (Some(s), false),
        Err(e) => {
            log_debug_errno!(e, "Failed to do shadow lookup for {what}, ignoring");
            (None, errno_is_privilege(e))
        }
    }
}

fn user_record(
    pwd: &Passwd,
    with_shadow: bool,
    what: std::fmt::Arguments<'_>,
    alias_name: Option<&str>,
) -> Result<UserRecord> {
    let (spwd, incomplete) = with_shadow_entry(with_shadow, what, || nss_spwd_for_passwd(pwd));
    let mut hr = nss_passwd_to_user_record(pwd, spwd.as_ref(), alias_name)?;
    hr.incomplete = incomplete;
    Ok(hr)
}

pub fn nss_user_record_by_name(name: &str, with_shadow: bool) -> Result<UserRecord> {
    user_record(
        &getpwnam_malloc(name)?,
        with_shadow,
        format_args!("user {name}"),
        Some(name),
    )
}

pub fn nss_user_record_by_uid(uid: uid_t, with_shadow: bool) -> Result<UserRecord> {
    user_record(
        &getpwuid_malloc(uid)?,
        with_shadow,
        format_args!("UID {uid}"),
        None,
    )
}

pub fn nss_group_to_group_record(
    grp: &Group,
    sgrp: Option<&GroupShadow>,
    alias_name: Option<&str>,
) -> Result<GroupRecord> {
    if grp.name.is_empty() || sgrp.is_some_and(|s| s.name != grp.name) {
        return Err(Errno::EINVAL);
    }

    let mut g = GroupRecord::new();
    g.group_name = Some(grp.name.clone());
    g.aliases = nss_valid_alias(&grp.name, alias_name);
    g.members = utf8_only_strv(&grp.mem).collect();
    g.gid = grp.gid;
    if let Some(s) = sgrp {
        g.hashed_password = hashed_password(&s.passwd);
        strv_extend_strv(&mut g.members, utf8_only_strv(&s.mem));
        g.administrators = utf8_only_strv(&s.adm).collect();
    }

    let mut b = Builder::new()
        .string("groupName", grp.name.as_str())
        .strv_non_empty("aliases", &g.aliases)
        .unsigned("gid", g.gid)
        .strv_non_empty("members", &g.members);
    if !g.hashed_password.is_empty() {
        b = b.pair(
            "privileged",
            Builder::new().strv("hashedPassword", &g.hashed_password),
        );
    }
    g.json = b
        .strv_non_empty("administrators", &g.administrators)
        .build();

    g.mask = UserRecordMask::REGULAR;
    g.mask
        .set(UserRecordMask::PRIVILEGED, !g.hashed_password.is_empty());
    Ok(g)
}

fn group_record(
    grp: &Group,
    with_shadow: bool,
    what: std::fmt::Arguments<'_>,
    alias_name: Option<&str>,
) -> Result<GroupRecord> {
    let (sgrp, incomplete) = with_shadow_entry(with_shadow, what, || nss_sgrp_for_group(grp));
    let mut g = nss_group_to_group_record(grp, sgrp.as_ref(), alias_name)?;
    g.incomplete = incomplete;
    Ok(g)
}

pub fn nss_group_record_by_name(name: &str, with_shadow: bool) -> Result<GroupRecord> {
    group_record(
        &getgrnam_malloc(name)?,
        with_shadow,
        format_args!("group {name}"),
        Some(name),
    )
}

pub fn nss_group_record_by_gid(gid: gid_t, with_shadow: bool) -> Result<GroupRecord> {
    group_record(
        &getgrgid_malloc(gid)?,
        with_shadow,
        format_args!("GID {gid}"),
        None,
    )
}

/// Walks through all users NSS knows. There can be only one at a time in a process.
pub(crate) struct PasswdIterator(());

impl PasswdIterator {
    pub(crate) fn new() -> Self {
        // SAFETY: starts from the beginning, and has no other effect.
        unsafe { libc::setpwent() };
        Self(())
    }

    /// `None` at the end.
    pub(crate) fn next(&mut self) -> Result<Option<Passwd>> {
        Errno::clear();
        // SAFETY: takes no arguments. No other thread walks through the list.
        let pw = unsafe { libc::getpwent() };
        // SAFETY: NULL or an entry, which stays valid until the next call.
        let Some(pw) = (unsafe { pw.as_ref() }) else {
            return end_of_list();
        };
        Ok(Some(Passwd {
            // SAFETY: a string of the entry.
            name: unsafe { text(pw.pw_name) },
            // SAFETY: the same.
            passwd: unsafe { text(pw.pw_passwd) },
            uid: pw.pw_uid,
            gid: pw.pw_gid,
            // SAFETY: the same.
            gecos: unsafe { text(pw.pw_gecos) },
            // SAFETY: the same.
            dir: unsafe { text(pw.pw_dir) },
            // SAFETY: the same.
            shell: unsafe { text(pw.pw_shell) },
        }))
    }
}

impl Drop for PasswdIterator {
    fn drop(&mut self) {
        // SAFETY: closes what `setpwent()` opened.
        unsafe { libc::endpwent() };
    }
}

/// Walks through all groups NSS knows. There can be only one at a time in a process.
pub(crate) struct GroupIterator(());

impl GroupIterator {
    pub(crate) fn new() -> Self {
        // SAFETY: starts from the beginning, and has no other effect.
        unsafe { libc::setgrent() };
        Self(())
    }

    /// `None` at the end.
    pub(crate) fn next(&mut self) -> Result<Option<Group>> {
        Errno::clear();
        // SAFETY: takes no arguments. No other thread walks through the list.
        let gr = unsafe { libc::getgrent() };
        // SAFETY: NULL or an entry, which stays valid until the next call.
        let Some(gr) = (unsafe { gr.as_ref() }) else {
            return end_of_list();
        };
        Ok(Some(Group {
            // SAFETY: a string of the entry.
            name: unsafe { text(gr.gr_name) },
            // SAFETY: the same.
            passwd: unsafe { text(gr.gr_passwd) },
            gid: gr.gr_gid,
            // SAFETY: a list of strings that ends with NULL.
            mem: unsafe { text_list(gr.gr_mem) },
        }))
    }
}

impl Drop for GroupIterator {
    fn drop(&mut self) {
        // SAFETY: closes what `setgrent()` opened.
        unsafe { libc::endgrent() };
    }
}

fn end_of_list<T>() -> Result<Option<T>> {
    match Errno::last_raw() {
        0 => Ok(None),
        e => Err(Errno::from_raw(e)),
    }
}
