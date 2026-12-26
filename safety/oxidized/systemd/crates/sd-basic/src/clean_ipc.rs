//! `src/shared/clean-ipc.c`: finds and removes the IPC objects of a user or group.

use std::ffi::CString;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::os::fd::AsFd;

use nix::dir::Dir;
use nix::fcntl::OFlag;
use nix::unistd::{UnlinkatFlags, unlinkat};

use crate::errno::errno_of;
use crate::fd_util::AT_FDCWD;
use crate::fileio::xopendirat;
use crate::path_util::dot_or_dot_dot;
use crate::stat_util::xfstatat;
use crate::user_util::{GID_INVALID, UID_INVALID, gid_is_valid, uid_is_valid};
use crate::{Errno, Result};

/// Whose objects, `*_INVALID` for not caring.
#[derive(Clone, Copy)]
struct Owner {
    uid: u32,
    gid: u32,
}

impl Owner {
    fn matches(self, uid: u32, gid: u32) -> bool {
        (uid_is_valid(self.uid) && uid == self.uid) || (gid_is_valid(self.gid) && gid == self.gid)
    }
}

/// Success sticks unless there is an error, and the last error wins.
fn note(ret: &mut Result<bool>, r: Result) {
    match r {
        Ok(()) if ret.is_ok() => *ret = Ok(true),
        Ok(()) => {}
        Err(e) => *ret = Err(e),
    }
}

/// One of the files in /proc/sysvipc/. `columns` are the numbers of those with the UID and the GID,
/// `attached` that with the number of processes that use the object, which keep it alive.
struct SysvKind {
    path: &'static str,
    n_columns: usize,
    columns: (usize, usize),
    attached: Option<usize>,
    /// For the messages.
    object: &'static str,
    removed: &'static str,
    remove: fn(i32) -> Result,
}

const SYSV_KINDS: [SysvKind; 3] = [
    SysvKind {
        path: "/proc/sysvipc/shm",
        n_columns: 11,
        columns: (7, 8),
        attached: Some(6),
        object: "SysV shared memory segment",
        removed: "SysV shared memory segment",
        remove: |id| {
            // SAFETY: no buffer is needed for removing.
            Errno::result(unsafe { libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut()) })
                .map(drop)
        },
    },
    SysvKind {
        path: "/proc/sysvipc/sem",
        n_columns: 8,
        columns: (4, 5),
        attached: None,
        object: "SysV semaphores object",
        removed: "SysV semaphore",
        // SAFETY: takes no pointers.
        remove: |id| Errno::result(unsafe { libc::semctl(id, 0, libc::IPC_RMID) }).map(drop),
    },
    SysvKind {
        path: "/proc/sysvipc/msg",
        n_columns: 11,
        columns: (7, 8),
        attached: None,
        object: "SysV message queue",
        removed: "SysV message queue",
        remove: |id| {
            // SAFETY: no buffer is needed for removing.
            Errno::result(unsafe { libc::msgctl(id, libc::IPC_RMID, std::ptr::null_mut()) })
                .map(drop)
        },
    },
];

/// The ID, if this is about an object to remove. `None` as well for lines that make no sense.
fn parse_sysvipc_line(line: &str, kind: &SysvKind, owner: Owner) -> Option<i32> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < kind.n_columns {
        return None;
    }
    let number = |i: usize| fields[i].parse::<u32>().ok();
    if kind.attached.is_some_and(|i| number(i) != Some(0)) {
        return None;
    }
    let id = fields[1].parse().ok()?;
    owner
        .matches(number(kind.columns.0)?, number(kind.columns.1)?)
        .then_some(id)
}

fn clean_sysvipc(kind: &SysvKind, owner: Owner, rm: bool) -> Result<bool> {
    let f = match File::open(kind.path) {
        Ok(f) => BufReader::new(f),
        Err(e) if errno_of(&e) == Errno::ENOENT => return Ok(false),
        Err(e) => return Err(log_warning_errno!(e, "Failed to open {}", kind.path)),
    };

    let mut ret = Ok(false);
    // The first line has the names of the columns.
    for line in f.lines().skip(1) {
        let line = line.map_err(|e| log_warning_errno!(e, "Failed to read {}", kind.path))?;
        let Some(id) = parse_sysvipc_line(&line, kind, owner) else {
            continue;
        };
        if !rm {
            return Ok(true);
        }
        match (kind.remove)(id) {
            Ok(()) => {
                log_debug!("Removed {} {id}.", kind.removed);
                note(&mut ret, Ok(()));
            }
            // Deleted in the meantime.
            Err(Errno::EIDRM | Errno::EINVAL) => {}
            Err(e) => note(
                &mut ret,
                Err(log_warning_errno!(
                    e,
                    "Failed to remove {} {id}",
                    kind.object
                )),
            ),
        }
    }
    ret
}

fn clean_posix_shm_internal(dirname: &str, mut dir: Dir, owner: Owner, rm: bool) -> Result<bool> {
    let mut ret = Ok(false);
    let names: Vec<String> = dir
        .iter()
        .map(|de| Ok(de?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_>>()
        .map_err(|e| log_warning_errno!(e, "Failed to read /dev/shm"))?;

    for name in names.iter().filter(|n| !dot_or_dot_dot(n)) {
        let st = match xfstatat(dir.as_fd(), name, false) {
            Ok(st) => st,
            Err(Errno::ENOENT) => continue,
            Err(e) => {
                let e = log_warning_errno!(
                    e,
                    "Failed to stat() POSIX shared memory segment {dirname}/{name}"
                );
                ret = Err(e);
                continue;
            }
        };

        let is_dir = st.st_mode & libc::S_IFMT == libc::S_IFDIR;
        if is_dir {
            match xopendirat(dir.as_fd(), name, OFlag::O_NOFOLLOW | OFlag::O_NOATIME) {
                Ok(kid) => {
                    if let Err(e) = clean_posix_shm_internal(name, kid, owner, rm) {
                        ret = Err(e);
                    }
                }
                Err(Errno::ENOENT) => {}
                Err(e) => {
                    ret = Err(log_warning_errno!(
                        e,
                        "Failed to enter shared memory directory {dirname}/{name}"
                    ));
                }
            }
        }

        if !owner.matches(st.st_uid, st.st_gid) {
            continue;
        }
        if !rm {
            return Ok(true);
        }

        let flags = if is_dir {
            UnlinkatFlags::RemoveDir
        } else {
            UnlinkatFlags::NoRemoveDir
        };
        match (unlinkat(&dir, name.as_str(), flags), is_dir) {
            (Ok(()), is_dir) => {
                let what = if is_dir { "directory" } else { "segment" };
                log_debug!("Removed POSIX shared memory {what} {name}");
                note(&mut ret, Ok(()));
            }
            (Err(Errno::ENOENT), _) => {}
            (Err(e), true) => {
                let e = log_warning_errno!(
                    e,
                    "Failed to remove POSIX shared memory directory {dirname}/{name}"
                );
                note(&mut ret, Err(e));
            }
            (Err(e), false) => {
                note(
                    &mut ret,
                    Err(log_warning_errno!(
                        e,
                        "Failed to remove POSIX shared memory segment {name}"
                    )),
                );
            }
        }
    }
    ret
}

/// `None` if there is no such directory.
fn open_dir(path: &str) -> Result<Option<Dir>> {
    match xopendirat(AT_FDCWD, path, OFlag::empty()) {
        Ok(dir) => Ok(Some(dir)),
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(log_warning_errno!(e, "Failed to open {path}")),
    }
}

fn clean_posix_shm(owner: Owner, rm: bool) -> Result<bool> {
    let Some(dir) = open_dir("/dev/shm")? else {
        return Ok(false);
    };
    clean_posix_shm_internal("/dev/shm", dir, owner, rm)
}

fn clean_posix_mq(owner: Owner, rm: bool) -> Result<bool> {
    let Some(mut dir) = open_dir("/dev/mqueue")? else {
        return Ok(false);
    };
    let names: Vec<String> = dir
        .iter()
        .map(|de| Ok(de?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_>>()
        .map_err(|e| log_warning_errno!(e, "Failed to read /dev/mqueue"))?;

    let mut ret = Ok(false);
    for name in names.iter().filter(|n| !dot_or_dot_dot(n)) {
        let st = match xfstatat(dir.as_fd(), name, false) {
            Ok(st) => st,
            Err(Errno::ENOENT) => continue,
            Err(e) => {
                ret = Err(log_warning_errno!(e, "Failed to stat() MQ segment {name}"));
                continue;
            }
        };
        if !owner.matches(st.st_uid, st.st_gid) {
            continue;
        }
        if !rm {
            return Ok(true);
        }

        let queue = CString::new(format!("/{name}")).map_err(|_e| Errno::EINVAL)?;
        // SAFETY: the string is NUL-terminated.
        match Errno::result(unsafe { libc::mq_unlink(queue.as_ptr()) }) {
            Ok(_) => {
                log_debug!("Removed POSIX message queue /{name}");
                note(&mut ret, Ok(()));
            }
            Err(Errno::ENOENT) => {}
            Err(e) => {
                note(
                    &mut ret,
                    Err(log_warning_errno!(
                        e,
                        "Failed to unlink POSIX message queue /{name}"
                    )),
                );
            }
        }
    }
    ret
}

/// Returns whether there were any objects. With `rm` they are removed, else the first one is enough.
/// Root is special: its objects are never removed, and always claimed to exist.
pub fn clean_ipc_internal(uid: libc::uid_t, gid: libc::gid_t, rm: bool) -> Result<bool> {
    let mut owner = Owner { uid, gid };
    if (uid == 0 || gid == 0) && !rm {
        return Ok(true);
    }
    if uid == 0 {
        owner.uid = UID_INVALID;
    }
    if gid == 0 {
        owner.gid = GID_INVALID;
    }
    if !uid_is_valid(owner.uid) && !gid_is_valid(owner.gid) {
        return Ok(false);
    }

    let mut ret = Ok(false);
    let steps: [&dyn Fn() -> Result<bool>; 5] = [
        &|| clean_sysvipc(&SYSV_KINDS[0], owner, rm),
        &|| clean_sysvipc(&SYSV_KINDS[1], owner, rm),
        &|| clean_sysvipc(&SYSV_KINDS[2], owner, rm),
        &|| clean_posix_shm(owner, rm),
        &|| clean_posix_mq(owner, rm),
    ];
    for step in steps {
        let r = step();
        if r != Ok(false) {
            if !rm {
                return r;
            }
            if ret == Ok(false) {
                ret = r;
            }
        }
    }
    ret
}

pub fn clean_ipc_by_uid(uid: libc::uid_t) -> Result<bool> {
    clean_ipc_internal(uid, GID_INVALID, true)
}

pub fn clean_ipc_by_gid(gid: libc::gid_t) -> Result<bool> {
    clean_ipc_internal(UID_INVALID, gid, true)
}

/// Whether the user or group has any objects, without removing them.
pub fn search_ipc(uid: libc::uid_t, gid: libc::gid_t) -> Result<bool> {
    clean_ipc_internal(uid, gid, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: Owner = Owner {
        uid: 1000,
        gid: GID_INVALID,
    };

    #[test]
    fn sysvipc_lines() {
        let shm = "         0          5   600      4096   1234   1234      0  1000   100  1000   100 1 2 3 4 5";
        assert_eq!(parse_sysvipc_line(shm, &SYSV_KINDS[0], OWNER), Some(5));
        let in_use = "         0          5   600      4096   1234   1234      2  1000   100  1000   100 1 2 3 4 5";
        assert_eq!(parse_sysvipc_line(in_use, &SYSV_KINDS[0], OWNER), None);
        assert_eq!(
            parse_sysvipc_line("0 7 600 1 1000 100 1000 100 0 0", &SYSV_KINDS[1], OWNER),
            Some(7)
        );
        assert_eq!(
            parse_sysvipc_line("0 7 600 1 1001 100 1000 100 0 0", &SYSV_KINDS[1], OWNER),
            None
        );
        assert_eq!(
            parse_sysvipc_line(
                "0 9 600 0 0 0 0 1000 100 1000 100 0 0 0",
                &SYSV_KINDS[2],
                OWNER
            ),
            Some(9)
        );
        assert_eq!(parse_sysvipc_line("garbage", &SYSV_KINDS[2], OWNER), None);
        let by_gid = Owner {
            uid: UID_INVALID,
            gid: 100,
        };
        assert_eq!(
            parse_sysvipc_line("0 7 600 1 1001 100 1000 100 0 0", &SYSV_KINDS[1], by_gid),
            Some(7)
        );
    }

    #[test]
    fn root_is_special() {
        assert_eq!(search_ipc(0, 0), Ok(true));
        assert_eq!(clean_ipc_internal(0, 0, true), Ok(false));
        assert_eq!(
            clean_ipc_internal(UID_INVALID, GID_INVALID, true),
            Ok(false)
        );
    }
}
