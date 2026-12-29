//! What a /dev/ and a /run/systemd/ have to have before anything runs.

use std::os::fd::AsFd;

use nix::fcntl::{AT_FDCWD, AtFlags, OFlag, open};
use nix::sys::stat::{Mode, fchmod};
use nix::unistd::{Gid, Uid, fchownat};

use crate::fs_util::{XOpenFlags, open_mkdir_at_full};
use crate::label_util::{mknodat_label, symlink_label};
use crate::missing_syscall::fchmodat2;
use crate::mkdir::mkdirat_label;
use crate::path_util::path_join;
use crate::stat_util::inode_type_to_string;
use crate::umask_util::UmaskGuard;
use crate::user_util::{GID_INVALID, UID_INVALID, gid_is_valid, uid_is_valid};
use crate::{Errno, Result};

fn owner(uid: libc::uid_t, gid: libc::gid_t) -> (Option<Uid>, Option<Gid>) {
    (
        uid_is_valid(uid).then(|| Uid::from_raw(uid)),
        gid_is_valid(gid).then(|| Gid::from_raw(gid)),
    )
}

pub fn dev_setup(prefix: Option<&str>, uid: libc::uid_t, gid: libc::gid_t) {
    if std::fs::exists("/proc/kcore").unwrap_or(false) {
        dev_symlink(prefix, "/proc/kcore", "/dev/core", uid, gid);
    }
    for (target, link) in [
        ("/proc/self/fd", "/dev/fd"),
        ("/proc/self/fd/0", "/dev/stdin"),
        ("/proc/self/fd/1", "/dev/stdout"),
        ("/proc/self/fd/2", "/dev/stderr"),
    ] {
        dev_symlink(prefix, target, link, uid, gid);
    }
}

fn dev_symlink(prefix: Option<&str>, target: &str, link: &str, uid: libc::uid_t, gid: libc::gid_t) {
    let n = prefix.map_or_else(|| link.to_owned(), |prefix| path_join(&[prefix, link]));
    if let Err(e) = symlink_label(target, &n) {
        log_debug_errno!(e, "Failed to symlink {target} to {n}");
    }
    if uid != UID_INVALID || gid != GID_INVALID {
        let (uid, gid) = owner(uid, gid);
        if let Err(e) = fchownat(AT_FDCWD, n.as_str(), uid, gid, AtFlags::AT_SYMLINK_NOFOLLOW) {
            log_debug_errno!(e, "Failed to chown {n}");
        }
    }
}

/// Creates a node of each type to mount over what a service must not see, in
/// `<parent_dir>/inaccessible/`, with access modes as tight as possible.
pub fn make_inaccessible_nodes(
    parent_dir: Option<&str>,
    uid: libc::uid_t,
    gid: libc::gid_t,
) -> Result {
    let parent_dir = parent_dir.unwrap_or("/run/systemd");
    let _umask = UmaskGuard::new(0);

    let parent_fd = open(
        parent_dir,
        OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_PATH,
        Mode::empty(),
    )?;
    let dir = open_mkdir_at_full(
        parent_fd.as_fd(),
        "inaccessible",
        OFlag::O_CLOEXEC,
        XOpenFlags::LABEL,
        0o755,
    )?;

    // The device nodes fail without the privileges for them, which is fine: whoever needs them
    // falls back to the socket.
    for inode_type in [
        libc::S_IFREG,
        libc::S_IFDIR,
        libc::S_IFIFO,
        libc::S_IFSOCK,
        libc::S_IFCHR,
        libc::S_IFBLK,
    ] {
        let name = inode_type_to_string(inode_type).ok_or(Errno::EINVAL)?;
        let path = path_join(&[parent_dir, name]);

        let r = if inode_type == libc::S_IFDIR {
            mkdirat_label(dir.as_fd(), name, 0, None)
        } else {
            mknodat_label(dir.as_fd(), name, inode_type, 0)
        };
        match r {
            Err(Errno::EEXIST) => {
                if let Err(e) = fchmodat2(dir.as_fd(), name, 0, libc::AT_SYMLINK_NOFOLLOW) {
                    log_debug_errno!(
                        e,
                        "Failed to adjust access mode of existing inode '{path}', ignoring"
                    );
                }
            }
            Err(e) => {
                log_debug_errno!(e, "Failed to create '{path}', ignoring");
                continue;
            }
            Ok(()) => {}
        }

        if uid_is_valid(uid) || gid_is_valid(gid) {
            let (uid, gid) = owner(uid, gid);
            if let Err(e) = fchownat(dir.as_fd(), name, uid, gid, AtFlags::AT_SYMLINK_NOFOLLOW) {
                log_debug_errno!(e, "Failed to chown '{path}', ignoring");
            }
        }
    }

    if let Err(e) = fchmod(&dir, Mode::from_bits_truncate(0o555)) {
        log_debug_errno!(
            e,
            "Failed to mark inaccessible directory read-only, ignoring"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rm_rf::{RemoveFlags, rm_rf};
    use crate::tmpfile_util::mkdtemp_malloc;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[test]
    fn nodes_and_links() {
        let p = mkdtemp_malloc(None).unwrap();
        std::fs::create_dir(path_join(&[&p, "dev"])).unwrap();
        dev_setup(Some(&p), UID_INVALID, GID_INVALID);
        for (link, target) in [
            ("dev/fd", "/proc/self/fd"),
            ("dev/stdin", "/proc/self/fd/0"),
            ("dev/stdout", "/proc/self/fd/1"),
            ("dev/stderr", "/proc/self/fd/2"),
        ] {
            assert_eq!(
                std::fs::read_link(path_join(&[&p, link])).unwrap().to_str(),
                Some(target)
            );
        }

        // Twice, as the second run finds everything already there.
        for _ in 0..2 {
            make_inaccessible_nodes(Some(&p), UID_INVALID, GID_INVALID).unwrap();
        }
        for (name, kind) in [
            ("reg", libc::S_IFREG),
            ("dir", libc::S_IFDIR),
            ("fifo", libc::S_IFIFO),
            ("sock", libc::S_IFSOCK),
        ] {
            let m = std::fs::symlink_metadata(path_join(&[&p, "inaccessible", name])).unwrap();
            assert_eq!(m.mode(), kind);
        }
        // Too tight for an ordinary user to remove them.
        for (d, mode) in [("inaccessible", 0o755), ("inaccessible/dir", 0o700)] {
            std::fs::set_permissions(path_join(&[&p, d]), std::fs::Permissions::from_mode(mode))
                .unwrap();
        }
        rm_rf(&p, RemoveFlags::ROOT | RemoveFlags::PHYSICAL).unwrap();
    }
}
