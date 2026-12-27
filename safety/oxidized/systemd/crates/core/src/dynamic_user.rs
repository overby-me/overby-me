//! `src/core/dynamic-user.c`: users that exist while a service runs.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::rc::{Rc, Weak};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, stat};
use sd_basic::clean_ipc::search_ipc;
use sd_basic::extract_word::{ExtractFlags, extract_many_words};
use sd_basic::fdset::FdSet;
use sd_basic::fileio::read_one_line_file;
use sd_basic::io_util::pwritev_full;
use sd_basic::random_util::random_bytes;
use sd_basic::serialize::{deserialize_fd, serialize_item_format};
use sd_basic::siphash24::siphash24;
use sd_basic::socket_util::{receive_one_fd_iov, send_one_fd_iov, socketpair};
use sd_basic::stat_util::fd_verify_linked;
use sd_basic::uid_classification::{DYNAMIC_UID_MAX, DYNAMIC_UID_MIN, uid_is_dynamic};
use sd_basic::user_util::{
    GID_INVALID, UID_INVALID, ValidUserFlags, getgrgid_malloc, getgrnam_malloc, getpwnam_malloc,
    getpwuid_malloc, parse_uid, take_etc_passwd_lock, valid_user_group_name,
};
use sd_basic::{Errno, Result, log_debug, log_error_errno};

use crate::manager::Manager;
use sd_basic::lock_util::PosixLockGuard;

/// Shared by all units that use the same name.
///
/// This only prepares for a user. The UID is picked on demand in a child process, as that involves
/// NSS, which PID 1 must not use. Parent and children share the outcome through the storage socket,
/// which is in one of three states:
///
/// - empty: no UID was needed so far.
/// - a datagram with a UID, but no descriptor: there is a static user of that name.
/// - a datagram with a UID and a descriptor of `/run/systemd/dynamic-uid/$UID`: this is a dynamic
///   user. The BSD lock on that file reserves the UID as long as any copy of the descriptor exists.
///
/// Access to the socket is serialized by a POSIX lock, which belongs to the process, since all of
/// them have the same descriptor.
pub struct DynamicUser {
    pub name: String,
    pub storage_socket: [OwnedFd; 2],
}

/// The user and group of a service, which are the same object if their names
/// are.
#[derive(Clone)]
pub struct DynamicCreds {
    pub user: Option<Rc<DynamicUser>>,
    pub group: Option<Rc<DynamicUser>>,
}

fn lock_path(uid: u32) -> String {
    format!("/run/systemd/dynamic-uid/{uid}")
}

fn dynamic_user_acquire(m: &mut Manager, name: &str) -> Result<Rc<DynamicUser>> {
    if let Some(d) = m.dynamic_users.get(name).and_then(Weak::upgrade) {
        m.dynamic_users_unclaimed.retain(|u| !Rc::ptr_eq(u, &d));
        return Ok(d);
    }
    if !valid_user_group_name(name, ValidUserFlags::ALLOW_NUMERIC) {
        return Err(Errno::EINVAL);
    }

    let (a, b) = socketpair(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0)?;
    let d = Rc::new(DynamicUser {
        name: name.into(),
        storage_socket: [a, b],
    });
    m.dynamic_users.insert(name.into(), Rc::downgrade(&d));
    Ok(d)
}

/// Turns something random or a hash into a UID in the right range.
fn uid_clamp_into_range(rnd: u32) -> u32 {
    rnd % (DYNAMIC_UID_MAX - DYNAMIC_UID_MIN + 1) + DYNAMIC_UID_MIN
}

/// Finds a free UID, and returns it with the lock on its file. The owners of the suggested paths are
/// tried first: these are the directories of the service, which then need no chown(). Next comes a
/// hash of the name, so that a service usually gets the same UID, and random ones last.
fn pick_uid(suggested_paths: &[String], name: &str) -> Result<(u32, OwnedFd)> {
    const HASH_KEY: [u8; 16] = [
        0x37, 0x53, 0x7e, 0x31, 0xcf, 0xce, 0x48, 0xf5, 0x8a, 0xbb, 0x39, 0x57, 0x8d, 0xd9, 0xec,
        0x59,
    ];
    const N_TRIES: usize = 98;

    let _ = nix::unistd::mkdir("/run/systemd/dynamic-uid", Mode::from_bits_truncate(0o755));

    let mut suggested = suggested_paths.iter();
    let mut hashed = false;
    for _ in 0..N_TRIES {
        let candidate = if let Some(path) = suggested.next() {
            let Ok(st) = stat(path.as_str()) else {
                continue;
            };
            st.st_uid
        } else if !hashed {
            hashed = true;
            uid_clamp_into_range(siphash24(name, &HASH_KEY) as u32)
        } else {
            let mut rnd = [0; 4];
            random_bytes(&mut rnd);
            uid_clamp_into_range(u32::from_ne_bytes(rnd))
        };
        if !uid_is_dynamic(candidate) {
            continue;
        }

        let lock_path = lock_path(candidate);
        let Some(lock_fd) = lock_uid_file(&lock_path)? else {
            continue;
        };

        // A superficial check whether the ID is taken by a static user.
        if getpwuid_malloc(candidate).is_ok()
            || getgrgid_malloc(candidate).is_ok()
            || search_ipc(candidate, candidate) != Ok(false)
        {
            let _ = nix::unistd::unlink(lock_path.as_str());
            continue;
        }

        // The name in there is for looking up the user by UID.
        let (written, r) = pwritev_full(lock_fd.as_fd(), &[name.as_bytes(), b"\n"], 0);
        if let Err(e) = r {
            let _ = nix::unistd::unlink(lock_path.as_str());
            return Err(e);
        }
        let _ = nix::unistd::ftruncate(&lock_fd, written as i64);
        return Ok((candidate, lock_fd));
    }
    Err(Errno::EBUSY)
}

/// `None` if the UID is in use.
fn lock_uid_file(lock_path: &str) -> Result<Option<OwnedFd>> {
    loop {
        let flags =
            OFlag::O_CREAT | OFlag::O_RDWR | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
        let lock_fd = open(lock_path, flags, Mode::from_bits_truncate(0o600))?;
        // SAFETY: takes no pointers.
        match Errno::result(unsafe {
            libc::flock(lock_fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB)
        }) {
            Err(Errno::EAGAIN) => return Ok(None),
            r => r?,
        };
        match fd_verify_linked(lock_fd.as_fd()) {
            // Somebody unlinked the file before we got the lock.
            Err(Errno::EIDRM) => {}
            r => return r.map(|()| Some(lock_fd)),
        }
    }
}

/// Takes the UID and lock out of the storage socket, which the caller has to have locked. `EAGAIN`
/// if there is nothing.
fn dynamic_user_pop(d: &DynamicUser) -> Result<(u32, Option<OwnedFd>)> {
    let mut uid = UID_INVALID.to_ne_bytes();
    let (_, lock_fd) =
        receive_one_fd_iov(d.storage_socket[0].as_fd(), &mut uid, libc::MSG_DONTWAIT)?;
    Ok((u32::from_ne_bytes(uid), lock_fd))
}

fn dynamic_user_push(d: &DynamicUser, uid: u32, lock_fd: Option<BorrowedFd<'_>>) -> Result {
    send_one_fd_iov(
        d.storage_socket[1].as_fd(),
        lock_fd,
        &uid.to_ne_bytes(),
        libc::MSG_DONTWAIT,
    )
}

fn unlink_uid_lock(lock_fd: Option<&OwnedFd>, uid: u32) {
    if lock_fd.is_some() {
        let _ = nix::unistd::unlink(lock_path(uid).as_str());
    }
}

/// The IDs of a static user or group of that name, `UID_INVALID` if there is none. `EILSEQ` if only
/// the other kind exists. The second one is the group of a user, `GID_INVALID` for a group.
fn static_ids(name: &str, is_user: bool) -> Result<(u32, u32)> {
    if let Ok(uid) = parse_uid(name) {
        return Ok((uid, GID_INVALID));
    }
    if is_user {
        match getpwnam_malloc(name) {
            Ok(p) => Ok((p.uid, p.gid)),
            Err(_) if getgrnam_malloc(name).is_ok() => Err(Errno::EILSEQ),
            Err(_) => Ok((UID_INVALID, GID_INVALID)),
        }
    } else {
        match getgrnam_malloc(name) {
            Ok(g) => Ok((g.gid, GID_INVALID)),
            Err(_) if getpwnam_malloc(name).is_ok() => Err(Errno::EILSEQ),
            Err(_) => Ok((UID_INVALID, GID_INVALID)),
        }
    }
}

/// Finds out the UID and GID of a user, or the GID of a group, which is then returned twice.
/// Allocates them if there is no such user or group yet.
fn dynamic_user_realize(
    d: &DynamicUser,
    suggested_dirs: &[String],
    is_user: bool,
) -> Result<(u32, u32)> {
    // Kept until we are done, so that nobody adds a user in the meantime.
    let mut _etc_passwd_lock_fd = None;
    let mut gid = GID_INVALID;

    let mut lock = PosixLockGuard::new(d.storage_socket[0].as_fd(), libc::LOCK_EX)?;
    let (num, uid_lock_fd) = match dynamic_user_pop(d) {
        Ok((num, uid_lock_fd)) => {
            if is_user && !uid_is_dynamic(num) {
                gid = getpwuid_malloc(num)?.gid;
            }
            (num, uid_lock_fd)
        }
        Err(Errno::EAGAIN) => {
            // Released while we look for something, so that nobody else blocks on our NSS lookups.
            drop(lock);

            // If /etc is read-only users cannot be added, so no lock is needed.
            match take_etc_passwd_lock(None) {
                Ok(fd) => _etc_passwd_lock_fd = Some(fd),
                Err(Errno::EROFS) => {}
                Err(e) => return Err(e),
            }

            let (mut num, static_gid) = static_ids(&d.name, is_user)?;
            gid = static_gid;
            let mut uid_lock_fd = None;
            if num == UID_INVALID {
                let (uid, fd) = pick_uid(suggested_dirs, &d.name)?;
                (num, uid_lock_fd) = (uid, Some(fd));
            }

            lock = PosixLockGuard::new(d.storage_socket[0].as_fd(), libc::LOCK_EX)
                .inspect_err(|_| unlink_uid_lock(uid_lock_fd.as_ref(), num))?;
            match dynamic_user_pop(d) {
                Err(Errno::EAGAIN) => (num, uid_lock_fd),
                r => {
                    // Somebody was faster, or something is wrong. Either way ours is not needed.
                    unlink_uid_lock(uid_lock_fd.as_ref(), num);
                    r?
                }
            }
        }
        Err(e) => return Err(e),
    };

    dynamic_user_push(d, num, uid_lock_fd.as_ref().map(AsFd::as_fd))?;
    drop(lock);
    Ok((
        num,
        if is_user && gid != GID_INVALID {
            gid
        } else {
            num
        },
    ))
}

/// The UID, `EAGAIN` if it was not picked yet.
pub fn dynamic_user_current(d: &DynamicUser) -> Result<u32> {
    let _lock = PosixLockGuard::new(d.storage_socket[0].as_fd(), libc::LOCK_EX)?;
    let (uid, lock_fd) = dynamic_user_pop(d)?;
    dynamic_user_push(d, uid, lock_fd.as_ref().map(AsFd::as_fd))?;
    Ok(uid)
}

/// Gives up the UID.
fn dynamic_user_close(d: &DynamicUser) -> Result {
    let _lock = PosixLockGuard::new(d.storage_socket[0].as_fd(), libc::LOCK_EX)?;
    let (uid, lock_fd) = match dynamic_user_pop(d) {
        Err(Errno::EAGAIN) => return Ok(()),
        r => r?,
    };
    unlink_uid_lock(lock_fd.as_ref(), uid);
    Ok(())
}

/// Drops the reference, and gives up the UID with the last one.
fn dynamic_user_destroy(d: Option<Rc<DynamicUser>>) {
    if let Some(d) = d.and_then(Rc::into_inner) {
        let _ = dynamic_user_close(&d);
    }
}

pub fn dynamic_user_serialize_one(
    d: Option<&DynamicUser>,
    key: &str,
    f: &mut String,
    fds: &mut FdSet,
) -> Result {
    let Some(d) = d else { return Ok(()) };
    let mut add = |fd: &OwnedFd| {
        fds.put_dup(fd.as_fd()).map_err(|e| {
            log_error_errno!(e, "Failed to add dynamic user storage fd to serialization")
        })
    };
    let (copy0, copy1) = (add(&d.storage_socket[0])?, add(&d.storage_socket[1])?);
    let _ = serialize_item_format(f, key, format_args!("{} {copy0} {copy1}", d.name));
    Ok(())
}

/// For reloads.
pub fn dynamic_user_serialize(m: &Manager, f: &mut String, fds: &mut FdSet) -> Result {
    for d in m.dynamic_users.values().filter_map(Weak::upgrade) {
        let _ = dynamic_user_serialize_one(Some(&d), "dynamic-user", f, fds);
    }
    Ok(())
}

/// For the executor, which has no manager.
pub fn dynamic_user_deserialize_standalone(value: &str, fds: &mut FdSet) -> Option<DynamicUser> {
    let mut p = Some(value);
    let words = extract_many_words(&mut p, None, ExtractFlags::empty());
    let (Ok([Some(name), Some(s0), Some(s1)]), None | Some("")) = (words, p) else {
        log_debug!("Unable to parse dynamic user line.");
        return None;
    };
    let fd0 = deserialize_fd(fds, &s0).ok()?;
    let fd1 = deserialize_fd(fds, &s1).ok()?;
    Some(DynamicUser {
        name,
        storage_socket: [fd0, fd1],
    })
}

/// Nobody refers to the user at first. What is not claimed until the next `dynamic_user_vacuum()`
/// goes away.
pub fn dynamic_user_deserialize_one(m: &mut Manager, value: &str, fds: &mut FdSet) {
    let Some(d) = dynamic_user_deserialize_standalone(value, fds) else {
        return;
    };
    if m.dynamic_users
        .get(&d.name)
        .is_some_and(|w| w.strong_count() > 0)
    {
        sd_basic::log_debug_errno!(Errno::EEXIST, "Failed to add dynamic user");
        return;
    }
    let d = Rc::new(d);
    m.dynamic_users.insert(d.name.clone(), Rc::downgrade(&d));
    m.dynamic_users_unclaimed.push(d);
}

/// Drops the users that no unit refers to, and with `close_user` their UIDs as well. This happens
/// after a reload.
pub fn dynamic_user_vacuum(m: &mut Manager, close_user: bool) {
    for d in std::mem::take(&mut m.dynamic_users_unclaimed) {
        if close_user {
            log_debug!("Removing orphaned dynamic user {}", d.name);
            let _ = dynamic_user_close(&d);
        }
    }
    m.dynamic_users.retain(|_, d| d.strong_count() > 0);
}

/// `ESRCH` if this is not one of ours.
pub fn dynamic_user_lookup_uid(m: &Manager, uid: u32) -> Result<String> {
    if !uid_is_dynamic(uid) {
        return Err(Errno::ESRCH);
    }
    let user = match read_one_line_file(&lock_path(uid)) {
        Err(Errno::ENOENT) => return Err(Errno::ESRCH),
        r => r?,
    };
    // The file might be stale.
    if user.is_empty() || dynamic_user_lookup_name(m, &user)? != uid {
        return Err(Errno::ESRCH);
    }
    Ok(user)
}

/// `ESRCH` if there is no such user, or if it has no UID yet, or a static one.
pub fn dynamic_user_lookup_name(m: &Manager, name: &str) -> Result<u32> {
    let d = m
        .dynamic_users
        .get(name)
        .and_then(Weak::upgrade)
        .ok_or(Errno::ESRCH)?;
    match dynamic_user_current(&d) {
        Ok(uid) if uid_is_dynamic(uid) => Ok(uid),
        Ok(_) | Err(Errno::EAGAIN) => Err(Errno::ESRCH),
        Err(e) => Err(e),
    }
}

/// The group defaults to the user. `None` if neither is given.
pub fn dynamic_creds_make(
    m: &mut Manager,
    user: Option<&str>,
    group: Option<&str>,
) -> Result<Option<DynamicCreds>> {
    if user.is_none() && group.is_none() {
        return Ok(None);
    }
    let u = user.map(|name| dynamic_user_acquire(m, name)).transpose()?;
    let g = match group {
        Some(name) if user != Some(name) => Some(dynamic_user_acquire(m, name)?),
        _ => u.clone(),
    };
    Ok(Some(DynamicCreds { user: u, group: g }))
}

/// Picks the UID and GID if that did not happen yet. Only for child processes, since this uses NSS.
pub fn dynamic_creds_realize(
    creds: &DynamicCreds,
    suggested_paths: &[String],
) -> Result<(u32, u32)> {
    let (mut uid, mut gid) = (UID_INVALID, GID_INVALID);
    if let Some(user) = &creds.user {
        (uid, gid) = dynamic_user_realize(user, suggested_paths, true)?;
    }
    if let Some(group) = &creds.group
        && !creds
            .user
            .as_ref()
            .is_some_and(|user| Rc::ptr_eq(user, group))
    {
        gid = dynamic_user_realize(group, suggested_paths, false)?.1;
    }
    Ok((uid, gid))
}

/// Drops the reference. The UID remains reserved while others have one, for which a serialization of
/// the storage socket counts.
pub fn dynamic_creds_unref(creds: Option<DynamicCreds>) {
    drop(creds);
}

/// Like `dynamic_creds_unref()`, and gives up the UID as well.
pub fn dynamic_creds_destroy(creds: Option<DynamicCreds>) {
    if let Some(creds) = creds {
        dynamic_user_destroy(creds.user);
        dynamic_user_destroy(creds.group);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::{ManagerTestRunFlags, manager_new};
    use sd_basic::runtime_scope::RuntimeScope;

    fn user(name: &str) -> DynamicUser {
        let (a, b) = socketpair(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0).unwrap();
        DynamicUser {
            name: name.into(),
            storage_socket: [a, b],
        }
    }

    #[test]
    fn uid_stays_in_storage() {
        let d = user("waldo");
        assert_eq!(dynamic_user_current(&d), Err(Errno::EAGAIN));
        dynamic_user_push(&d, 61234, None).unwrap();
        assert_eq!(dynamic_user_current(&d), Ok(61234));
        assert_eq!(dynamic_user_current(&d), Ok(61234));
        dynamic_user_close(&d).unwrap();
        assert_eq!(dynamic_user_current(&d), Err(Errno::EAGAIN));
    }

    #[test]
    fn units_share_users_by_name() {
        let flags = ManagerTestRunFlags::MINIMAL | ManagerTestRunFlags::DONT_OPEN_EXECUTOR;
        let m = &mut *manager_new(RuntimeScope::System, flags).unwrap();
        assert!(dynamic_creds_make(m, None, None).unwrap().is_none());
        assert_eq!(
            dynamic_creds_make(m, Some("not:valid"), None).err(),
            Some(Errno::EINVAL)
        );

        let one = dynamic_creds_make(m, Some("waldo"), None).unwrap().unwrap();
        let two = dynamic_creds_make(m, Some("waldo"), Some("fred"))
            .unwrap()
            .unwrap();
        let (user, group) = (two.user.clone().unwrap(), two.group.clone().unwrap());
        assert!(
            Rc::ptr_eq(one.user.as_ref().unwrap(), &user)
                && Rc::ptr_eq(one.group.as_ref().unwrap(), &user)
        );
        assert_eq!((user.name.as_str(), group.name.as_str()), ("waldo", "fred"));
        assert_eq!(dynamic_user_lookup_name(m, "waldo"), Err(Errno::ESRCH));
        dynamic_user_push(&user, 61234, None).unwrap();
        assert_eq!(dynamic_user_lookup_name(m, "waldo"), Ok(61234));
        drop((user, group));

        // The UID is only given up with the last reference.
        let weak = Rc::downgrade(one.user.as_ref().unwrap());
        dynamic_creds_destroy(Some(one));
        assert_eq!(dynamic_user_current(&weak.upgrade().unwrap()), Ok(61234));
        dynamic_creds_destroy(Some(two));
        assert!(weak.upgrade().is_none());
        assert_eq!(dynamic_user_lookup_name(m, "waldo"), Err(Errno::ESRCH));
    }

    #[test]
    fn users_are_claimed_after_a_reload() {
        let flags = ManagerTestRunFlags::MINIMAL | ManagerTestRunFlags::DONT_OPEN_EXECUTOR;
        let m = &mut *manager_new(RuntimeScope::System, flags).unwrap();
        let creds = dynamic_creds_make(m, Some("waldo"), Some("fred")).unwrap();
        dynamic_user_push(creds.as_ref().unwrap().user.as_ref().unwrap(), 61234, None).unwrap();
        let (mut f, mut fds) = (String::new(), FdSet::new());
        dynamic_user_serialize(m, &mut f, &mut fds).unwrap();
        dynamic_creds_unref(creds);
        dynamic_user_vacuum(m, false);
        assert!(m.dynamic_users.is_empty());

        for line in f.lines() {
            dynamic_user_deserialize_one(m, line.strip_prefix("dynamic-user=").unwrap(), &mut fds);
        }
        assert_eq!(m.dynamic_users.len(), 2);
        let creds = dynamic_creds_make(m, Some("waldo"), None).unwrap().unwrap();
        dynamic_user_vacuum(m, true);
        assert_eq!(m.dynamic_users.keys().collect::<Vec<_>>(), ["waldo"]);
        assert_eq!(
            dynamic_user_current(creds.user.as_ref().unwrap()),
            Ok(61234)
        );
    }

    #[test]
    fn hashed_uid_is_in_range() {
        assert!(uid_is_dynamic(uid_clamp_into_range(0)));
        assert!(uid_is_dynamic(uid_clamp_into_range(u32::MAX)));
    }

    #[test]
    fn serialization_keeps_the_storage() {
        let d = user("waldo");
        dynamic_user_push(&d, 61234, None).unwrap();
        let (mut f, mut fds) = (String::new(), FdSet::new());
        dynamic_user_serialize_one(Some(&d), "dynamic-user", &mut f, &mut fds).unwrap();
        drop(d);
        let value = f.strip_prefix("dynamic-user=").unwrap().trim_end();
        let d = dynamic_user_deserialize_standalone(value, &mut fds).unwrap();
        assert_eq!((d.name.as_str(), fds.len()), ("waldo", 0));
        assert_eq!(dynamic_user_current(&d), Ok(61234));
        assert!(dynamic_user_deserialize_standalone("waldo 1", &mut fds).is_none());
    }
}
