//! `src/nss-systemd/userdb-glue.c`: looks records up and writes them into the buffer of the caller.
//!
//! Where everything is in the buffer, and when it is too small, is the same as in C.

use std::ffi::{c_char, c_long, c_ulong};
use std::mem::MaybeUninit;

use libc::{gid_t, uid_t};
use sd_basic::env_util::secure_getenv_bool;
use sd_basic::time::USEC_PER_DAY;
use sd_basic::user_util::{PASSWORD_LOCKED_AND_INVALID, PASSWORD_SEE_SHADOW};
use sd_basic::{Errno, Result};
use sd_userdb::user_record_nss::{nss_group_record_by_gid, nss_group_record_by_name};
use sd_userdb::userdb::{
    groupdb_by_gid, groupdb_by_name, membershipdb_by_group_strv, userdb_by_name, userdb_by_uid,
};
use sd_userdb::{GroupRecord, UserDBFlags, UserRecord};

use crate::{Blocked, Failure, Lookup, is_blocked};

/// `struct sgrp`, which the libc crate does not have.
#[repr(C)]
pub struct Sgrp {
    pub sg_namp: *mut c_char,
    pub sg_passwd: *mut c_char,
    pub sg_adm: *mut *mut c_char,
    pub sg_mem: *mut *mut c_char,
}

const PTR: usize = size_of::<*mut c_char>();

/// What is left of the buffer of the caller.
pub struct Buffer<'a>(&'a mut [MaybeUninit<u8>]);

impl<'a> Buffer<'a> {
    /// # Safety
    /// There are `len` bytes at `buffer`, and nobody else uses them during `'a`.
    pub unsafe fn new(buffer: *mut c_char, len: usize) -> Self {
        if buffer.is_null() {
            return Self(&mut []);
        }
        // SAFETY: that is what the caller guarantees, and these bytes may be anything.
        Self(unsafe { std::slice::from_raw_parts_mut(buffer.cast(), len) })
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn check_room(&self, required: usize) -> Result {
        if self.len() < required {
            Err(Errno::ERANGE)
        } else {
            Ok(())
        }
    }

    /// The first `n` bytes, which are not left any more.
    fn take(&mut self, n: usize) -> Result<&'a mut [MaybeUninit<u8>]> {
        let (first, rest) = std::mem::take(&mut self.0)
            .split_at_mut_checked(n)
            .ok_or(Errno::ERANGE)?;
        self.0 = rest;
        Ok(first)
    }

    pub fn string(&mut self, s: &str) -> Result<*mut c_char> {
        let place = self.take(s.len() + 1)?;
        for (to, from) in place.iter_mut().zip(s.bytes().chain([0])) {
            to.write(from);
        }
        Ok(place.as_mut_ptr().cast())
    }

    /// Room for the pointers to `n` strings, and the null pointer that ends the list.
    fn list(&mut self, n: usize) -> Result<List<'a>> {
        Ok(List(self.take((n + 1) * PTR)?))
    }

    /// `ALIGN_PTR()`, and a list with nothing in it.
    pub fn aligned_empty_list(&mut self) -> Result<*mut *mut c_char> {
        self.take(self.0.as_ptr().cast::<u8>().align_offset(PTR))?;
        self.list(0)?.fill(&[])
    }
}

struct List<'a>(&'a mut [MaybeUninit<u8>]);

impl List<'_> {
    #[expect(
        clippy::cast_ptr_alignment,
        reason = "like upstream we expect an aligned buffer, but it is written to as if it were not"
    )]
    fn fill(self, strings: &[*mut c_char]) -> Result<*mut *mut c_char> {
        if self.0.len() != (strings.len() + 1) * PTR {
            return Err(Errno::EINVAL);
        }
        let list = self.0.as_mut_ptr().cast::<*mut c_char>();
        for (i, s) in strings.iter().chain([&std::ptr::null_mut()]).enumerate() {
            // SAFETY: there is room for one more than there are strings.
            unsafe { list.wrapping_add(i).write_unaligned(*s) };
        }
        Ok(list)
    }
}

/// `strlen() + 1` of all of them.
pub fn size_of_strings(strings: &[&str]) -> usize {
    strings.iter().map(|s| s.len() + 1).sum()
}

pub fn nss_glue_userdb_flags() -> UserDBFlags {
    // glibc asks its other modules itself. Where this one is linked into a program it has to ask for them, which systemd-userdbd does.
    let mut flags = if cfg!(libc_in_rust) {
        UserDBFlags::DIRECTLY
    } else {
        UserDBFlags::EXCLUDE_NSS
    };
    // PID 1 sets this for itself when it looks for a dynamic UID, since otherwise the lookup would ask it.
    if secure_getenv_bool("SYSTEMD_NSS_DYNAMIC_BYPASS") == Ok(true) {
        flags |= UserDBFlags::EXCLUDE_DYNAMIC_USER;
    }
    flags
}

/// The strings of a `struct passwd` in the order they have in the buffer.
pub struct PasswdStrings<'a> {
    pub name: &'a str,
    pub passwd: &'a str,
    pub gecos: &'a str,
    pub dir: &'a str,
    pub shell: &'a str,
}

pub fn nss_pack_passwd(
    s: &PasswdStrings,
    uid: uid_t,
    gid: gid_t,
    mut buffer: Buffer,
) -> Result<libc::passwd> {
    buffer.check_room(size_of_strings(&[
        s.name, s.passwd, s.gecos, s.dir, s.shell,
    ]))?;
    Ok(libc::passwd {
        pw_name: buffer.string(s.name)?,
        pw_passwd: buffer.string(s.passwd)?,
        pw_uid: uid,
        pw_gid: gid,
        pw_gecos: buffer.string(s.gecos)?,
        pw_dir: buffer.string(s.dir)?,
        pw_shell: buffer.string(s.shell)?,
    })
}

/// Every record that was loaded has a name.
fn name_of(name: Option<&String>) -> Result<&str> {
    name.map(String::as_str).ok_or(Errno::EINVAL)
}

pub fn nss_pack_user_record(hr: &UserRecord, buffer: Buffer) -> Result<libc::passwd> {
    let name = name_of(hr.user_name.as_ref())?;
    let strings = PasswdStrings {
        name,
        passwd: PASSWORD_SEE_SHADOW,
        gecos: hr.real_name().unwrap_or(name),
        dir: hr.home_directory(),
        shell: hr.shell(),
    };
    nss_pack_passwd(&strings, hr.uid, hr.gid(), buffer)
}

fn in_days(usec: u64) -> c_long {
    if usec == u64::MAX {
        -1
    } else {
        (usec / USEC_PER_DAY) as c_long
    }
}

/// Without any of the limits, which are to be filled in.
pub fn nss_pack_spwd(name: &str, hashed: &str, mut buffer: Buffer) -> Result<libc::spwd> {
    buffer.check_room(size_of_strings(&[name, hashed]))?;
    Ok(libc::spwd {
        sp_namp: buffer.string(name)?,
        sp_pwdp: buffer.string(hashed)?,
        sp_lstchg: -1,
        sp_min: -1,
        sp_max: -1,
        sp_warn: -1,
        sp_inact: -1,
        sp_expire: -1,
        // This appears to be what everybody does.
        sp_flag: c_ulong::MAX,
    })
}

fn first_password(hashed_password: &[String]) -> &str {
    hashed_password
        .first()
        .map_or(PASSWORD_LOCKED_AND_INVALID, String::as_str)
}

pub fn nss_pack_user_record_shadow(hr: &UserRecord, buffer: Buffer) -> Result<libc::spwd> {
    let spwd = nss_pack_spwd(
        name_of(hr.user_name.as_ref())?,
        first_password(&hr.hashed_password),
        buffer,
    )?;
    Ok(libc::spwd {
        // 0 would mean that the password has to be changed at the next login.
        sp_lstchg: if hr.last_password_change_usec == 0 {
            1
        } else {
            in_days(hr.last_password_change_usec)
        },
        sp_min: in_days(hr.password_change_min_usec),
        sp_max: in_days(hr.password_change_max_usec),
        sp_warn: in_days(hr.password_change_warn_usec),
        sp_inact: in_days(hr.password_change_inactive_usec),
        sp_expire: if hr.locked == Some(true) || hr.not_after_usec == 0 {
            1
        } else {
            in_days(hr.not_after_usec)
        },
        ..spwd
    })
}

/// The list of members is at the beginning of the buffer, which is expected to be aligned.
pub fn nss_pack_group_record(
    g: &GroupRecord,
    extra_members: &[String],
    mut buffer: Buffer,
) -> Result<libc::group> {
    let name = name_of(g.group_name.as_ref())?;
    let extra = extra_members.iter().filter(|m| !g.members.contains(m));
    let members: Vec<&str> = g.members.iter().chain(extra).map(String::as_str).collect();
    buffer.check_room(
        (members.len() + 1) * PTR
            + size_of_strings(&members)
            + size_of_strings(&[name, PASSWORD_SEE_SHADOW]),
    )?;

    let list = buffer.list(members.len())?;
    let members = members
        .iter()
        .map(|m| buffer.string(m))
        .collect::<Result<Vec<_>>>()?;
    Ok(libc::group {
        gr_mem: list.fill(&members)?,
        gr_name: buffer.string(name)?,
        gr_passwd: buffer.string(PASSWORD_SEE_SHADOW)?,
        gr_gid: g.gid,
    })
}

pub fn nss_pack_group_record_shadow(hr: &GroupRecord, mut buffer: Buffer) -> Result<Sgrp> {
    let name = name_of(hr.group_name.as_ref())?;
    let hashed = first_password(&hr.hashed_password);
    let strings = |l: &[String]| (l.len() + 1) * PTR + l.iter().map(|s| s.len() + 1).sum::<usize>();
    buffer.check_room(
        size_of_strings(&[name, hashed]) + strings(&hr.administrators) + strings(&hr.members),
    )?;

    let sg_mem = buffer.list(hr.members.len())?;
    let sg_adm = buffer.list(hr.administrators.len())?;
    let members = hr
        .members
        .iter()
        .map(|s| buffer.string(s))
        .collect::<Result<Vec<_>>>()?;
    let administrators = hr
        .administrators
        .iter()
        .map(|s| buffer.string(s))
        .collect::<Result<Vec<_>>>()?;
    Ok(Sgrp {
        sg_mem: sg_mem.fill(&members)?,
        sg_adm: sg_adm.fill(&administrators)?,
        sg_namp: buffer.string(name)?,
        sg_passwd: buffer.string(hashed)?,
    })
}

/// `ESRCH` is that there is no such record. After other errors another module shall be asked.
pub fn found<T>(r: Result<T>) -> Lookup<T> {
    r.map_err(|e| {
        if e == Errno::ESRCH {
            Failure::NotFound
        } else {
            Failure::Unavail(e)
        }
    })
}

/// The same for where it is fine if there is none.
fn found_or_none<T>(r: Result<T>) -> Lookup<Option<T>> {
    match found(r) {
        Ok(t) => Ok(Some(t)),
        Err(Failure::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn members_of(group: &str, flags: UserDBFlags) -> Lookup<Vec<String>> {
    found_or_none(membershipdb_by_group_strv(group, flags)).map(Option::unwrap_or_default)
}

fn not_blocked() -> Lookup {
    if is_blocked() {
        Err(Failure::NotFound)
    } else {
        Ok(())
    }
}

pub fn userdb_getpwnam(name: &str, buffer: Buffer) -> Lookup<libc::passwd> {
    not_blocked()?;
    let hr = found(userdb_by_name(
        name,
        None,
        nss_glue_userdb_flags() | UserDBFlags::SUPPRESS_SHADOW,
    ))?;
    nss_pack_user_record(&hr, buffer).map_err(Failure::TryAgain)
}

pub fn userdb_getpwuid(uid: uid_t, buffer: Buffer) -> Lookup<libc::passwd> {
    not_blocked()?;
    let hr = found(userdb_by_uid(
        uid,
        None,
        nss_glue_userdb_flags() | UserDBFlags::SUPPRESS_SHADOW,
    ))?;
    nss_pack_user_record(&hr, buffer).map_err(Failure::TryAgain)
}

pub fn userdb_getspnam(name: &str, buffer: Buffer) -> Lookup<libc::spwd> {
    not_blocked()?;
    let hr = found(userdb_by_name(name, None, nss_glue_userdb_flags()))?;
    // We were not allowed to see the part this is about.
    if hr.incomplete {
        return Err(Failure::NotFound);
    }
    nss_pack_user_record_shadow(&hr, buffer).map_err(Failure::TryAgain)
}

pub fn userdb_getgrnam(name: &str, buffer: Buffer) -> Lookup<libc::group> {
    not_blocked()?;
    let flags = nss_glue_userdb_flags() | UserDBFlags::SUPPRESS_SHADOW;
    let g = found_or_none(groupdb_by_name(name, None, flags))?;
    let members = members_of(name, flags)?;
    let g = match g {
        Some(g) => g,
        None if members.is_empty() => return Err(Failure::NotFound),
        None => {
            // We are to extend a group that only other modules know. glibc merges groups if the name and the GID are the same,
            // so we need the GID, and have to ask it. The block keeps us from being asked in turn.
            let _blocked = Blocked::new().map_err(Failure::Unavail)?;
            found(nss_group_record_by_name(name, false))?
        }
    };
    nss_pack_group_record(&g, &members, buffer).map_err(Failure::TryAgain)
}

pub fn userdb_getgrgid(gid: gid_t, buffer: Buffer) -> Lookup<libc::group> {
    not_blocked()?;
    let flags = nss_glue_userdb_flags() | UserDBFlags::SUPPRESS_SHADOW;
    let ours = found_or_none(groupdb_by_gid(gid, None, flags))?;
    let from_nss = ours.is_none();
    let g = match ours {
        Some(g) => g,
        None => {
            // As above, only that here it is the name which is missing.
            let _blocked = Blocked::new().map_err(Failure::Unavail)?;
            found(nss_group_record_by_gid(gid, false))?
        }
    };
    let members = members_of(
        name_of(g.group_name.as_ref()).map_err(Failure::Unavail)?,
        flags,
    )?;
    if from_nss && members.is_empty() {
        // There is nothing to add to what the other module says.
        return Err(Failure::NotFound);
    }
    nss_pack_group_record(&g, &members, buffer).map_err(Failure::TryAgain)
}

pub fn userdb_getsgnam(name: &str, buffer: Buffer) -> Lookup<Sgrp> {
    not_blocked()?;
    let hr = found(groupdb_by_name(name, None, nss_glue_userdb_flags()))?;
    if hr.incomplete {
        return Err(Failure::NotFound);
    }
    nss_pack_group_record_shadow(&hr, buffer).map_err(Failure::TryAgain)
}
