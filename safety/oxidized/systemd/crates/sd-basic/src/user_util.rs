//! `src/basic/user-util.c`

use std::ffi::{CStr, CString};
use std::io::{BufRead, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::{AccessFlags, access};

use crate::chase::{ChaseFlags, chaseat};
use crate::env_util::secure_getenv;
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::lock_util::unposix_lock;
use crate::mkdir::mkdir_parents;
use crate::parse_util::{
    SAFE_ATO_REFUSE_LEADING_WHITESPACE, SAFE_ATO_REFUSE_LEADING_ZERO, SAFE_ATO_REFUSE_PLUS_MINUS,
    safe_atou_full,
};
use crate::path_util::{
    NAME_MAX, empty_or_root, empty_to_root, path_in_set, path_is_absolute, path_is_normalized,
    path_is_valid, path_join, path_simplify,
};
use crate::sd_messages::SD_MESSAGE_UNSAFE_USER_NAME;
use crate::string_util::string_has_cc;
use crate::terminal_util::isatty_safe;
use crate::utf8::utf8_is_valid;
use crate::{Errno, Result};

use libc::{gid_t, uid_t};

/// Users managed by systemd-homed, see https://systemd.io/UIDS-GIDS.
pub const HOME_UID_MIN: uid_t = 60001;
pub const HOME_UID_MAX: uid_t = 60513;
/// Users mapped from the host into a container.
pub const MAP_UID_MIN: uid_t = 60514;
pub const MAP_UID_MAX: uid_t = 60577;

pub const UID_INVALID: uid_t = uid_t::MAX;
pub const GID_INVALID: gid_t = gid_t::MAX;
pub const UID_NOBODY: uid_t = 65534;
pub const GID_NOBODY: gid_t = 65534;
/// The conventional size of what is delegated to a user namespace.
pub const USERNS_RANGE_SIZE: u32 = 0x10000;
/// Whom root of the host is mapped to by an idmapped mount: the last user that signed 32-bit
/// interfaces can deal with, the "nobody" of the container with the ID 0x7fff.
pub const UID_MAPPED_ROOT: uid_t = i32::MAX as uid_t - 1;
pub const GID_MAPPED_ROOT: gid_t = i32::MAX as gid_t - 1;

pub const NOBODY_USER_NAME: &str = "nobody";
pub const NOBODY_GROUP_NAME: &str = "nobody";
pub const DEFAULT_USER_SHELL: &str = "/bin/bash";
pub const NOLOGIN: &str = "/usr/bin/nologin";

pub const ETC_PASSWD_LOCK_FILENAME: &str = ".pwd.lock";
pub const ETC_PASSWD_LOCK_PATH: &str = "/etc/.pwd.lock";
pub const PASSWD_FILES: [&str; 2] = ["/etc/passwd", "/usr/lib/passwd"];
pub const GROUP_FILES: [&str; 2] = ["/etc/group", "/usr/lib/group"];

pub const PASSWORD_LOCKED_AND_INVALID: &str = "!*";
/// The password is in the shadow file.
pub const PASSWORD_SEE_SHADOW: &str = "x";
/// No password is needed.
pub const PASSWORD_NONE: &str = "";
/// systemd-firstboot shall ask for the password.
pub const PASSWORD_UNPROVISIONED: &str = "!unprovisioned";

pub fn hashed_password_is_locked_or_invalid(password: Option<&str>) -> bool {
    password.is_some_and(|p| !p.starts_with('$'))
}

/// `strerror()` of an error that looking up a user returned.
pub fn strerror_user(e: Errno) -> String {
    strerror_account(e, "user")
}

pub fn strerror_group(e: Errno) -> String {
    strerror_account(e, "group")
}

fn strerror_account(e: Errno, kind: &str) -> String {
    match e {
        Errno::ESRCH => format!("Unknown {kind}"),
        Errno::ENOEXEC => format!("Not a system {kind}"),
        _ => crate::errno::strerror(e),
    }
}

/// Upstream's `ERRNO_IS_BAD_ACCOUNT()`.
pub fn errno_is_bad_account(e: Errno) -> bool {
    matches!(e, Errno::ESRCH | Errno::ENOEXEC)
}

/// Excludes -1, in 32 as well as in 16 bits.
pub fn uid_is_valid(uid: uid_t) -> bool {
    uid != UID_INVALID && uid != 0xffff
}

pub fn gid_is_valid(gid: gid_t) -> bool {
    uid_is_valid(gid)
}

/// Very strict, since callers look up as a name what is not a number. `ENXIO` for a number that is
/// not valid as a UID.
pub fn parse_uid(s: &str) -> Result<uid_t> {
    let base = 10
        | SAFE_ATO_REFUSE_PLUS_MINUS
        | SAFE_ATO_REFUSE_LEADING_ZERO
        | SAFE_ATO_REFUSE_LEADING_WHITESPACE;
    let uid = safe_atou_full(s, base)?;
    if uid_is_valid(uid) {
        Ok(uid)
    } else {
        Err(Errno::ENXIO)
    }
}

pub fn parse_gid(s: &str) -> Result<gid_t> {
    parse_uid(s)
}

/// `A-B`, or just `A`. The bounds are inclusive.
pub fn parse_uid_range(s: &str) -> Result<(uid_t, uid_t)> {
    let mut p = Some(s);
    let word = extract_first_word(&mut p, Some("-"), ExtractFlags::DONT_COALESCE_SEPARATORS)?
        .ok_or(Errno::EINVAL)?;
    let l = parse_uid(&word)?;
    let u = match p {
        None => l,
        Some("") => return Err(Errno::EINVAL),
        Some(u) => parse_uid(u)?,
    };
    if l > u {
        return Err(Errno::EINVAL);
    }
    Ok((l, u))
}

fn getuid() -> uid_t {
    nix::unistd::getuid().as_raw()
}

/// The owner of the terminal, or whom we run as.
pub fn getlogname_malloc() -> String {
    let stdin = std::io::stdin();
    let uid = if isatty_safe(stdin.as_fd())
        && let Ok(st) = fstat(&stdin)
    {
        st.st_uid
    } else {
        getuid()
    };
    uid_to_name(uid)
}

pub fn getusername_malloc() -> String {
    secure_getenv("USER").unwrap_or_else(|| uid_to_name(getuid()))
}

pub fn is_nologin_shell(shell: &str) -> bool {
    path_in_set(
        shell,
        &[
            "/bin/nologin",
            "/sbin/nologin",
            "/usr/bin/nologin",
            "/usr/sbin/nologin",
            // Less friendly, since they print nothing.
            "/bin/false",
            "/usr/bin/false",
            "/bin/true",
            "/usr/bin/true",
        ],
    )
}

pub fn shell_is_placeholder(shell: Option<&str>) -> bool {
    shell.is_none_or(|s| s.is_empty() || is_nologin_shell(s))
}

/// `DEFAULT_USER_SHELL` if it exists, else /bin/sh.
pub fn default_root_shell_at(rfd: BorrowedFd<'_>) -> &'static str {
    match chaseat(rfd, rfd, DEFAULT_USER_SHELL, ChaseFlags::empty()) {
        Ok(_) => DEFAULT_USER_SHELL,
        Err(e) => {
            if e != Errno::ENOENT {
                crate::log_debug_errno!(e, "Failed to look up shell '{DEFAULT_USER_SHELL}'");
            }
            "/bin/sh"
        }
    }
}

pub fn default_root_shell(root: Option<&str>) -> &'static str {
    let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH;
    match open(empty_to_root(root), flags, Mode::empty()) {
        Ok(rfd) => default_root_shell_at(rfd.as_fd()),
        Err(_) => "/bin/sh",
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct UserCredsFlags: u32 {
        /// Make up the records of root and nobody only if the database lacks them. Has no effect
        /// if only the IDs are asked for, which nobody is supposed to change.
        const PREFER_NSS = 1 << 0;
        /// Accept a UID without a record.
        const ALLOW_MISSING = 1 << 1;
        /// Leave out a home directory or shell that is not valid.
        const CLEAN = 1 << 2;
        /// Leave out a home directory or shell that only stands for none, like / and nologin.
        const SUPPRESS_PLACEHOLDER = 1 << 3;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ValidUserFlags: u32 {
        /// Refuse only the worst names.
        const RELAX = 1 << 0;
        /// Log if a name is only valid because of `RELAX`.
        const WARN = 1 << 1;
        const ALLOW_NUMERIC = 1 << 2;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserCreds {
    /// The given name, or for a number the one in the database. `None` if that has none.
    pub username: Option<String>,
    pub uid: uid_t,
    pub gid: gid_t,
    pub home: Option<String>,
    pub shell: Option<String>,
}

/// What the caller asks for, as upstream tells from the return parameters that are not NULL.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Want {
    Uid,
    Ids,
    All,
}

/// `ENOMEDIUM` for users other than root and nobody.
fn synthesize_user_creds(username: &str, flags: UserCredsFlags, want: Want) -> Result<UserCreds> {
    let placeholders = !flags.contains(UserCredsFlags::SUPPRESS_PLACEHOLDER);
    match username {
        "root" | "0" => Ok(UserCreds {
            username: Some("root".to_owned()),
            uid: 0,
            gid: 0,
            home: Some("/root".to_owned()),
            shell: (want == Want::All).then(|| default_root_shell(None).to_owned()),
        }),
        NOBODY_USER_NAME | "65534" if synthesize_nobody() => Ok(UserCreds {
            username: Some(NOBODY_USER_NAME.to_owned()),
            uid: UID_NOBODY,
            gid: GID_NOBODY,
            home: placeholders.then(|| "/".to_owned()),
            shell: placeholders.then(|| NOLOGIN.to_owned()),
        }),
        _ => Err(Errno::ENOMEDIUM),
    }
}

fn get_user_creds_internal(username: &str, flags: UserCredsFlags, want: Want) -> Result<UserCreds> {
    if !flags.contains(UserCredsFlags::PREFER_NSS) || want != Want::All {
        match synthesize_user_creds(username, flags, want) {
            Err(Errno::ENOMEDIUM) => {}
            r => return r,
        }
    }

    let (found, by_uid) = match parse_uid(username) {
        Ok(u) => (getpwuid_malloc(u), Some(u)),
        Err(_) => (getpwnam_malloc(username), None),
    };
    let pw = match found {
        Ok(pw) => pw,
        Err(e) => {
            if let Some(uid) = by_uid
                && flags.contains(UserCredsFlags::ALLOW_MISSING)
                && want == Want::Uid
            {
                return Ok(UserCreds {
                    username: None,
                    uid,
                    gid: GID_INVALID,
                    home: None,
                    shell: None,
                });
            }
            if flags.contains(UserCredsFlags::PREFER_NSS)
                && let Ok(creds) = synthesize_user_creds(username, flags, want)
            {
                return Ok(creds);
            }
            return Err(e);
        }
    };
    if !uid_is_valid(pw.uid) || (want >= Want::Ids && !gid_is_valid(pw.gid)) {
        return Err(Errno::EBADMSG);
    }

    let suppress = flags.contains(UserCredsFlags::SUPPRESS_PLACEHOLDER);
    // Not normalized, since some setups have /./ in there.
    let unclean = |p: &str| {
        flags.contains(UserCredsFlags::CLEAN) && !(path_is_valid(p) && path_is_absolute(p))
    };
    let drop_home = (suppress && empty_or_root(Some(&pw.dir))) || unclean(&pw.dir);
    let drop_shell = (suppress && shell_is_placeholder(Some(&pw.shell))) || unclean(&pw.shell);
    Ok(UserCreds {
        // Several users may have the same UID. Then a name stays what the caller said.
        username: Some(if by_uid.is_some() {
            pw.name
        } else {
            username.to_owned()
        }),
        uid: pw.uid,
        gid: pw.gid,
        home: (!drop_home).then_some(pw.dir),
        shell: (!drop_shell).then_some(pw.shell),
    })
}

/// The user with a name or UID. `ESRCH` if there is none.
pub fn get_user_creds(username: &str, flags: UserCredsFlags) -> Result<UserCreds> {
    get_user_creds_internal(username, flags, Want::All)
}

/// Upstream's `get_user_creds()` without home directory and shell, for which root and nobody are
/// never looked up.
pub fn get_user_creds_ids(
    username: &str,
    flags: UserCredsFlags,
) -> Result<(Option<String>, uid_t, gid_t)> {
    get_user_creds_internal(username, flags, Want::Ids).map(|c| (c.username, c.uid, c.gid))
}

/// Upstream's `get_user_creds()` for nothing but the name and UID, for which there need not be a
/// record if the flags say so.
pub fn get_user_creds_uid(
    username: &str,
    flags: UserCredsFlags,
) -> Result<(Option<String>, uid_t)> {
    get_user_creds_internal(username, flags, Want::Uid).map(|c| (c.username, c.uid))
}

fn synthesize_group_creds(groupname: &str) -> Result<(Option<String>, gid_t)> {
    match groupname {
        "root" | "0" => Ok((Some("root".to_owned()), 0)),
        NOBODY_GROUP_NAME | "65534" if synthesize_nobody() => {
            Ok((Some(NOBODY_GROUP_NAME.to_owned()), GID_NOBODY))
        }
        _ => Err(Errno::ENOMEDIUM),
    }
}

/// The group with a name or GID. `ESRCH` if there is none.
pub fn get_group_creds(groupname: &str, flags: UserCredsFlags) -> Result<(Option<String>, gid_t)> {
    if !flags.contains(UserCredsFlags::PREFER_NSS) {
        match synthesize_group_creds(groupname) {
            Err(Errno::ENOMEDIUM) => {}
            r => return r,
        }
    }
    let (found, by_gid) = match parse_gid(groupname) {
        Ok(g) => (getgrgid_malloc(g), Some(g)),
        Err(_) => (getgrnam_malloc(groupname), None),
    };
    let gr = match found {
        Ok(gr) => gr,
        Err(e) => {
            if let Some(gid) = by_gid
                && flags.contains(UserCredsFlags::ALLOW_MISSING)
            {
                return Ok((None, gid));
            }
            if flags.contains(UserCredsFlags::PREFER_NSS)
                && let Ok(creds) = synthesize_group_creds(groupname)
            {
                return Ok(creds);
            }
            return Err(e);
        }
    };
    if !gid_is_valid(gr.gid) {
        return Err(Errno::EBADMSG);
    }
    Ok((
        Some(if by_gid.is_some() {
            gr.name
        } else {
            groupname.to_owned()
        }),
        gr.gid,
    ))
}

/// The number, if there is no name.
pub fn uid_to_name(uid: uid_t) -> String {
    if uid == 0 {
        return "root".to_owned();
    }
    if uid == UID_NOBODY && synthesize_nobody() {
        return NOBODY_USER_NAME.to_owned();
    }
    getpwuid_malloc(uid).map_or_else(|_| uid.to_string(), |pw| pw.name)
}

/// The number, if there is no name.
pub fn gid_to_name(gid: gid_t) -> String {
    if gid == 0 {
        return "root".to_owned();
    }
    if gid == GID_NOBODY && synthesize_nobody() {
        return NOBODY_GROUP_NAME.to_owned();
    }
    getgrgid_malloc(gid).map_or_else(|_| gid.to_string(), |gr| gr.name)
}

/// Whether we are in the group.
pub fn in_gid(gid: gid_t) -> Result<bool> {
    if nix::unistd::getgid().as_raw() == gid || nix::unistd::getegid().as_raw() == gid {
        return Ok(true);
    }
    if !gid_is_valid(gid) {
        return Err(Errno::EINVAL);
    }
    Ok(getgroups_alloc()?.contains(&gid))
}

pub fn in_group(name: &str) -> Result<bool> {
    in_gid(get_group_creds(name, UserCredsFlags::empty())?.1)
}

/// Without duplicates.
pub fn merge_gid_lists(list1: &[gid_t], list2: &[gid_t]) -> Vec<gid_t> {
    let mut result = Vec::with_capacity(list1.len() + list2.len());
    for gid in list1.iter().chain(list2) {
        if !result.contains(gid) {
            result.push(*gid);
        }
    }
    result
}

/// Our supplementary groups.
pub fn getgroups_alloc() -> Result<Vec<gid_t>> {
    let mut gids = vec![0; 8];
    for _ in 0..10 {
        // SAFETY: the buffer has room for as many entries as given.
        match Errno::result(unsafe { libc::getgroups(gids.len() as i32, gids.as_mut_ptr()) }) {
            Ok(n) => {
                gids.truncate(n as usize);
                return Ok(gids);
            }
            Err(Errno::EINVAL) => {}
            Err(e) => return Err(e),
        }
        // Another thread may change the size in between, so this is a loop.
        // SAFETY: with a size of 0 nothing is written.
        let n = Errno::result(unsafe { libc::getgroups(0, std::ptr::null_mut()) })?;
        gids.resize((n as usize).max(1), 0);
    }
    Err(Errno::EINVAL)
}

fn is_usable_path(p: &str) -> bool {
    path_is_valid(p) && path_is_absolute(p)
}

/// From `$HOME` or the database.
pub fn get_home_dir() -> Result<String> {
    if let Some(e) = secure_getenv("HOME").filter(|e| is_usable_path(e)) {
        return Ok(path_simplify(&e));
    }
    let u = getuid();
    if u == 0 {
        return Ok("/root".to_owned());
    }
    if u == UID_NOBODY && synthesize_nobody() {
        return Ok("/".to_owned());
    }
    let dir = getpwuid_malloc(u)?.dir;
    if is_usable_path(&dir) {
        Ok(path_simplify(&dir))
    } else {
        Err(Errno::EINVAL)
    }
}

/// From `$SHELL` or the database.
pub fn get_shell() -> Result<String> {
    if let Some(e) = secure_getenv("SHELL").filter(|e| is_usable_path(e)) {
        return Ok(path_simplify(&e));
    }
    let u = getuid();
    if u == 0 {
        return Ok(default_root_shell(None).to_owned());
    }
    if u == UID_NOBODY && synthesize_nobody() {
        return Ok(NOLOGIN.to_owned());
    }
    let shell = getpwuid_malloc(u)?.shell;
    if is_usable_path(&shell) {
        Ok(path_simplify(&shell))
    } else {
        Err(Errno::EINVAL)
    }
}

/// Sets the real, effective and saved IDs, as far as they are valid, and the supplementary groups.
pub fn fully_set_uid_gid(uid: uid_t, gid: gid_t, supplementary_gids: &[gid_t]) -> Result {
    maybe_setgroups(supplementary_gids)?;
    if gid_is_valid(gid) {
        // SAFETY: takes numbers only.
        Errno::result(unsafe { libc::setresgid(gid, gid, gid) })?;
    }
    if uid_is_valid(uid) {
        // SAFETY: takes numbers only.
        Errno::result(unsafe { libc::setresuid(uid, uid, uid) })?;
    }
    Ok(())
}

pub fn reset_uid_gid() -> Result {
    fully_set_uid_gid(0, 0, &[])
}

/// Locks the user database until the descriptor is closed, like `lckpwdf()` but without a signal
/// for the timeout. shadow-utils takes this lock too, before its own ones per file.
pub fn take_etc_passwd_lock(root: Option<&str>) -> Result<OwnedFd> {
    let path = path_join(&[root.unwrap_or_default(), ETC_PASSWD_LOCK_PATH]);
    let _ = mkdir_parents(&path, 0o755);
    let flags =
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NOFOLLOW;
    let fd = open(path.as_str(), flags, Mode::S_IRUSR | Mode::S_IWUSR)
        .map_err(|e| crate::log_debug_errno!(e, "Cannot open {path}"))?;
    unposix_lock(fd.as_fd(), libc::LOCK_EX)
        .map_err(|e| crate::log_debug_errno!(e, "Locking {path} failed"))?;
    Ok(fd)
}

/// Names that we make up have to be valid in the strict sense: POSIX, and some more rules. For
/// names from elsewhere there is `RELAX`, since others ignore POSIX and even accept `@`.
pub fn valid_user_group_name(u: &str, flags: ValidUserFlags) -> bool {
    if u.is_empty() {
        return false;
    }
    if parse_uid(u).is_ok() {
        return flags.contains(ValidUserFlags::ALLOW_NUMERIC);
    }
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());

    if flags.contains(ValidUserFlags::RELAX) {
        // What would break /etc/passwd, or is special in the name of a home directory.
        if u.starts_with(' ')
            || u.ends_with(' ')
            || !utf8_is_valid(u)
            || string_has_cc(u, "")
            || u.contains([':', '/'])
        {
            return false;
        }
        // Might be mistaken for a UID, also for one that is out of range or negative.
        if digits(u) || u.strip_prefix('-').is_some_and(digits) {
            return false;
        }
        if matches!(u, "." | "..") {
            return false;
        }
        if flags.contains(ValidUserFlags::WARN)
            && !valid_user_group_name(u, ValidUserFlags::empty())
        {
            crate::log_struct!(
                crate::log::LOG_NOTICE,
                ["USER_GROUP_NAME" => u, "MESSAGE_ID" => SD_MESSAGE_UNSAFE_USER_NAME],
                "Accepting user/group name '{u}', which does not match strict user/group name rules."
            );
        }
        return true;
    }

    // Stricter than POSIX: no dots, since chown separates user and group with one.
    let b = u.as_bytes();
    if !(b[0].is_ascii_alphabetic() || b[0] == b'_') {
        return false;
    }
    if !b[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return false;
    }
    // The name has to fit into utmp, a field of 32 bytes.
    const LOGIN_NAME_MAX: usize = 256;
    b.len() <= LOGIN_NAME_MAX.min(NAME_MAX).min(31)
}

pub fn valid_gecos(d: &str) -> bool {
    utf8_is_valid(d) && !string_has_cc(d, "") && !d.contains(':')
}

/// Replaces with spaces what would break /etc/passwd.
pub fn mangle_gecos(d: &str) -> String {
    d.chars()
        .map(|c| if c < ' ' || c == ':' { ' ' } else { c })
        .collect()
}

pub fn valid_home(p: &str) -> bool {
    !p.is_empty()
        && utf8_is_valid(p)
        && !string_has_cc(p, "")
        && path_is_absolute(p)
        && path_is_normalized(p)
        && !p.contains(':')
}

/// Ignores /etc/shells, which is about normal users only, and /etc may be empty.
pub fn valid_shell(p: &str) -> bool {
    valid_home(p) && !p.ends_with('/')
}

/// `setgroups()`, unless all groups shall be dropped and a user namespace does not allow it.
pub fn maybe_setgroups(list: &[gid_t]) -> Result {
    if list.is_empty() {
        // Without a mapping of GIDs the kernel refuses.
        match std::fs::read("/proc/self/gid_map") {
            Ok(map) if map.is_empty() => {
                crate::log_debug!("Skipping setgroups(), /proc/self/gid_map is empty");
                return Ok(());
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(crate::errno::errno_of(&e)),
        }
        match std::fs::read("/proc/self/setgroups") {
            Ok(content) if content.trim_ascii_end() == b"deny" => {
                crate::log_debug!("Skipping setgroups(), /proc/self/setgroups is set to 'deny'");
                return Ok(());
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(crate::errno::errno_of(&e)),
        }
    }
    // SAFETY: the list has as many entries as given.
    Errno::result(unsafe { libc::setgroups(list.len(), list.as_ptr()) }).map(drop)
}

/// Whether "nobody" always is 65534. The file is for old systems where that is not so.
pub fn synthesize_nobody() -> bool {
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| access("/etc/systemd/dont-synthesize-nobody", AccessFlags::F_OK).is_err())
}

/// Accepts a name or UID.
pub fn is_this_me(username: &str) -> Result<bool> {
    Ok(get_user_creds_uid(username, UserCredsFlags::ALLOW_MISSING)?.1 == getuid())
}

/// `$SYSTEMD_HOME_ROOT` overrides it for debugging.
pub fn get_home_root() -> String {
    secure_getenv("SYSTEMD_HOME_ROOT")
        .filter(|e| path_is_absolute(e) && path_is_normalized(e))
        .unwrap_or_else(|| "/home".to_owned())
}

/// `struct passwd`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Passwd {
    pub name: String,
    pub passwd: String,
    pub uid: uid_t,
    pub gid: gid_t,
    pub gecos: String,
    pub dir: String,
    pub shell: String,
}

/// `struct group`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Group {
    pub name: String,
    pub passwd: String,
    pub gid: gid_t,
    pub mem: Vec<String>,
}

/// The next record that parses, where like in glibc comments and broken lines are skipped.
fn next_record<T>(f: &mut dyn BufRead, parse: impl Fn(&[&str]) -> Option<T>) -> Result<Option<T>> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if f.read_until(b'\n', &mut line)
            .map_err(|e| crate::errno::errno_of(&e))?
            == 0
        {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_ascii_start().trim_end_matches('\n');
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        if let Some(record) = parse(&text.split(':').collect::<Vec<_>>()) {
            return Ok(Some(record));
        }
    }
}

/// An entry that stands for others, which come from NIS. It has no ID.
fn is_nis_entry(name: &str) -> bool {
    name.starts_with(['+', '-'])
}

/// Such an entry can consist of the name alone.
fn nis_fields<'a, const N: usize>(fields: &[&'a str]) -> Vec<&'a str> {
    let mut fields = fields.to_vec();
    if matches!(fields.as_slice(), [name] if is_nis_entry(name)) {
        fields.resize(N, "");
    }
    fields
}

fn put_id(name: &str, id: u32) -> String {
    if is_nis_entry(name) {
        String::new()
    } else {
        id.to_string()
    }
}

/// The next record of a file like /etc/passwd.
pub fn fgetpwent_sane(f: &mut dyn BufRead) -> Result<Option<Passwd>> {
    next_record(f, |fields| {
        let fields = nis_fields::<4>(fields);
        let [name, passwd, uid, gid, rest @ ..] = fields.as_slice() else {
            return None;
        };
        let id = |s: &str| {
            if s.is_empty() && is_nis_entry(name) {
                Some(0)
            } else {
                s.parse().ok()
            }
        };
        let field = |i: usize| rest.get(i).copied().unwrap_or_default().to_owned();
        Some(Passwd {
            name: (*name).to_owned(),
            passwd: (*passwd).to_owned(),
            uid: id(uid)?,
            gid: id(gid)?,
            gecos: field(0),
            dir: field(1),
            shell: rest.get(2..).unwrap_or_default().join(":"),
        })
    })
}

/// The next record of a file like /etc/group.
pub fn fgetgrent_sane(f: &mut dyn BufRead) -> Result<Option<Group>> {
    next_record(f, |fields| {
        let fields = nis_fields::<3>(fields);
        let [name, passwd, gid, rest @ ..] = fields.as_slice() else {
            return None;
        };
        let id = |s: &str| {
            if s.is_empty() && is_nis_entry(name) {
                Some(0)
            } else {
                s.parse().ok()
            }
        };
        Some(Group {
            name: (*name).to_owned(),
            passwd: (*passwd).to_owned(),
            gid: id(gid)?,
            mem: name_list(rest.first().copied().unwrap_or_default()),
        })
    })
}

/// `struct spwd`. Numbers that are missing are -1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shadow {
    pub name: String,
    pub passwd: String,
    /// In days, like all the others, and since 1970, like `expire`.
    pub lstchg: i64,
    pub min: i64,
    pub max: i64,
    pub warn: i64,
    pub inact: i64,
    pub expire: i64,
    pub flag: i64,
}

/// `struct sgrp`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupShadow {
    pub name: String,
    pub passwd: String,
    pub adm: Vec<String>,
    pub mem: Vec<String>,
}

fn name_list(field: &str) -> Vec<String> {
    field
        .split(',')
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The next record of a file like /etc/shadow.
pub fn fgetspent_sane(f: &mut dyn BufRead) -> Result<Option<Shadow>> {
    next_record(f, |fields| {
        let [name, passwd, numbers @ ..] = fields else {
            return None;
        };
        let number = |i: usize| match numbers.get(i).copied().unwrap_or_default().trim() {
            "" => Some(-1),
            n => n.parse().ok(),
        };
        Some(Shadow {
            name: (*name).to_owned(),
            passwd: (*passwd).to_owned(),
            lstchg: number(0)?,
            min: number(1)?,
            max: number(2)?,
            warn: number(3)?,
            inact: number(4)?,
            expire: number(5)?,
            flag: number(6)?,
        })
    })
}

/// The next record of a file like /etc/gshadow.
pub fn fgetsgent_sane(f: &mut dyn BufRead) -> Result<Option<GroupShadow>> {
    next_record(f, |fields| {
        let [name, passwd, adm, mem] = fields else {
            return None;
        };
        Some(GroupShadow {
            name: (*name).to_owned(),
            passwd: (*passwd).to_owned(),
            adm: name_list(adm),
            mem: name_list(mem),
        })
    })
}

/// `EINVAL` for what would not be the same record when read back.
fn put_record(f: &mut dyn Write, fields: &[&str]) -> Result {
    if fields.iter().any(|s| s.contains([':', '\n'])) {
        return Err(Errno::EINVAL);
    }
    writeln!(f, "{}", fields.join(":")).map_err(|e| crate::errno::errno_of(&e))
}

pub fn putpwent_sane(pw: &Passwd, f: &mut dyn Write) -> Result {
    let (uid, gid) = (put_id(&pw.name, pw.uid), put_id(&pw.name, pw.gid));
    put_record(
        f,
        &[
            &pw.name, &pw.passwd, &uid, &gid, &pw.gecos, &pw.dir, &pw.shell,
        ],
    )
}

pub fn putgrent_sane(gr: &Group, f: &mut dyn Write) -> Result {
    put_record(
        f,
        &[
            &gr.name,
            &gr.passwd,
            &put_id(&gr.name, gr.gid),
            &gr.mem.join(","),
        ],
    )
}

pub fn putspent_sane(sp: &Shadow, f: &mut dyn Write) -> Result {
    let numbers = [
        sp.lstchg, sp.min, sp.max, sp.warn, sp.inact, sp.expire, sp.flag,
    ];
    let numbers = numbers.map(|n| {
        if n == -1 {
            String::new()
        } else {
            n.to_string()
        }
    });
    let fields = [&sp.name, &sp.passwd]
        .into_iter()
        .chain(&numbers)
        .map(String::as_str);
    put_record(f, &fields.collect::<Vec<_>>())
}

pub fn putsgent_sane(sg: &GroupShadow, f: &mut dyn Write) -> Result {
    put_record(
        f,
        &[&sg.name, &sg.passwd, &sg.adm.join(","), &sg.mem.join(",")],
    )
}

/// Tries one file after the other, those that do not exist are skipped.
fn search_files<T>(
    files: &[&str],
    next: fn(&mut dyn BufRead) -> Result<Option<T>>,
    mut visit: impl FnMut(T) -> Result<bool>,
) -> Result {
    for fname in files {
        let mut f = match std::fs::File::open(fname) {
            Ok(f) => std::io::BufReader::new(f),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(crate::errno::errno_of(&e)),
        };
        while let Some(record) = next(&mut f)? {
            if visit(record)? {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// The first record with the name, if given, and the UID, if valid. `ESRCH` if there is none.
pub fn lookup_pwent_in_files(files: &[&str], name: Option<&str>, uid: uid_t) -> Result<Passwd> {
    let mut found = None;
    search_files(files, fgetpwent_sane, |pw| {
        if name.is_none_or(|n| n == pw.name) && (!uid_is_valid(uid) || uid == pw.uid) {
            found = Some(pw);
        }
        Ok(found.is_some())
    })?;
    found.ok_or(Errno::ESRCH)
}

/// The first record with the name, if given, and the GID, if valid. `ESRCH` if there is none.
pub fn lookup_grent_in_files(files: &[&str], name: Option<&str>, gid: gid_t) -> Result<Group> {
    let mut found = None;
    search_files(files, fgetgrent_sane, |gr| {
        if name.is_none_or(|n| n == gr.name) && (!gid_is_valid(gid) || gid == gr.gid) {
            found = Some(gr);
        }
        Ok(found.is_some())
    })?;
    found.ok_or(Errno::ESRCH)
}

/// The given group, and all that have the user as a member.
pub fn lookup_groups_in_files(files: &[&str], name: &str, gid: gid_t) -> Result<Vec<gid_t>> {
    let max = sysconf_ngroups_max()?;
    let mut gids = vec![gid];
    search_files(files, fgetgrent_sane, |gr| {
        if !gids.contains(&gr.gid) && gr.mem.iter().any(|m| m == name) {
            if gids.len() >= max {
                return Err(Errno::ENOBUFS);
            }
            gids.push(gr.gid);
        }
        Ok(false)
    })?;
    Ok(gids)
}

fn sysconf(name: libc::c_int) -> Option<usize> {
    // SAFETY: accepts any number.
    usize::try_from(unsafe { libc::sysconf(name) })
        .ok()
        .filter(|n| *n > 0)
}

pub fn sysconf_ngroups_max() -> Result<usize> {
    sysconf(libc::_SC_NGROUPS_MAX).ok_or(Errno::EOPNOTSUPP)
}

/// Text from the database is only displayed or compared, so it need not be UTF-8.
///
/// # Safety
/// The pointer is NULL or a string.
unsafe fn text(p: *const libc::c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: up to the caller.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// Calls one of the `get*_r()` functions with a buffer that grows until the record fits, and
/// converts the record while that buffer is still there.
fn nss_lookup<R, T>(
    size_hint: libc::c_int,
    call: impl Fn(*mut R, *mut libc::c_char, usize, *mut *mut R) -> libc::c_int,
    convert: impl Fn(&R) -> T,
) -> Result<T> {
    let mut size = sysconf(size_hint).unwrap_or(4096);
    loop {
        let mut record = std::mem::MaybeUninit::<R>::zeroed();
        let mut buf: Vec<libc::c_char> = vec![0; size];
        let mut result = std::ptr::null_mut();
        match call(record.as_mut_ptr(), buf.as_mut_ptr(), size, &raw mut result) {
            0 if result.is_null() => return Err(Errno::ESRCH),
            // SAFETY: the call succeeded, so this points to the record.
            0 => return Ok(convert(unsafe { &*result })),
            libc::ERANGE => size = size.checked_mul(2).ok_or(Errno::ENOMEM)?,
            // What getpwnam(3) may return if there is no such user.
            libc::ENOENT | libc::ESRCH | libc::EBADF | libc::EPERM => return Err(Errno::ESRCH),
            e => return Err(Errno::from_raw(e)),
        }
    }
}

fn convert_passwd(pw: &libc::passwd) -> Passwd {
    let strings = [
        pw.pw_name,
        pw.pw_passwd,
        pw.pw_gecos,
        pw.pw_dir,
        pw.pw_shell,
    ];
    // SAFETY: in a record that the C library filled in these are strings, or NULL.
    let [name, passwd, gecos, dir, shell] = strings.map(|p| unsafe { text(p) });
    Passwd {
        name,
        passwd,
        uid: pw.pw_uid,
        gid: pw.pw_gid,
        gecos,
        dir,
        shell,
    }
}

fn convert_group(gr: &libc::group) -> Group {
    // SAFETY: in a record that the C library filled in these are strings, or NULL.
    let [name, passwd] = [gr.gr_name, gr.gr_passwd].map(|p| unsafe { text(p) });
    let mut mem = Vec::new();
    let mut p = gr.gr_mem;
    while !p.is_null() {
        // SAFETY: the list goes on until a NULL, and there we stop.
        let member = unsafe { *p };
        if member.is_null() {
            break;
        }
        // SAFETY: what is in the list before the NULL are strings.
        mem.push(unsafe { text(member) });
        p = p.wrapping_add(1);
    }
    Group {
        name,
        passwd,
        gid: gr.gr_gid,
        mem,
    }
}

fn account_name(name: &str) -> Result<CString> {
    if name.is_empty() {
        return Err(Errno::EINVAL);
    }
    CString::new(name).map_err(|_e| Errno::EINVAL)
}

/// `ESRCH` if there is no such user.
pub fn getpwnam_malloc(name: &str) -> Result<Passwd> {
    let name = account_name(name)?;
    nss_lookup(
        libc::_SC_GETPW_R_SIZE_MAX,
        // SAFETY: the buffer has the size given, and the name ends with NUL.
        |pw, buf, size, result| unsafe { libc::getpwnam_r(name.as_ptr(), pw, buf, size, result) },
        convert_passwd,
    )
}

/// `ESRCH` if there is no such user.
pub fn getpwuid_malloc(uid: uid_t) -> Result<Passwd> {
    if !uid_is_valid(uid) {
        return Err(Errno::EINVAL);
    }
    nss_lookup(
        libc::_SC_GETPW_R_SIZE_MAX,
        // SAFETY: the buffer has the size given.
        |pw, buf, size, result| unsafe { libc::getpwuid_r(uid, pw, buf, size, result) },
        convert_passwd,
    )
}

/// `ESRCH` if there is no such group.
pub fn getgrnam_malloc(name: &str) -> Result<Group> {
    let name = account_name(name)?;
    nss_lookup(
        libc::_SC_GETGR_R_SIZE_MAX,
        // SAFETY: the buffer has the size given, and the name ends with NUL.
        |gr, buf, size, result| unsafe { libc::getgrnam_r(name.as_ptr(), gr, buf, size, result) },
        convert_group,
    )
}

/// `ESRCH` if there is no such group.
pub fn getgrgid_malloc(gid: gid_t) -> Result<Group> {
    if !gid_is_valid(gid) {
        return Err(Errno::EINVAL);
    }
    nss_lookup(
        libc::_SC_GETGR_R_SIZE_MAX,
        // SAFETY: the buffer has the size given.
        |gr, buf, size, result| unsafe { libc::getgrgid_r(gid, gr, buf, size, result) },
        convert_group,
    )
}

/// The given group, and all that the user is in.
pub fn getgrouplist_malloc(user: &str, gid: gid_t) -> Result<Vec<gid_t>> {
    let user = account_name(user)?;
    let max = sysconf_ngroups_max()?;
    let mut gids = vec![0; max];
    let mut n = max as libc::c_int;
    // SAFETY: the buffer has room for as many entries as given.
    if unsafe { libc::getgrouplist(user.as_ptr(), gid, gids.as_mut_ptr(), &raw mut n) } < 0 {
        return Err(Errno::EIO);
    }
    gids.truncate(n as usize);
    Ok(gids)
}

/// Sets the supplementary groups to those of the user.
pub fn initgroups_wrapper(user: &str, gid: gid_t) -> Result {
    let user = account_name(user)?;
    // SAFETY: the name ends with NUL.
    Errno::result(unsafe { libc::initgroups(user.as_ptr(), gid) }).map(drop)
}

#[cfg(test)]
#[path = "tests/user_util.rs"]
mod tests;
