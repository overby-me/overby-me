//! The top-level directories of an otherwise empty root file system, which may only have /usr/.

use std::os::fd::{AsFd, BorrowedFd};

use nix::fcntl::{AtFlags, OFlag, open};
use nix::sys::stat::{Mode, mkdirat};
use nix::unistd::{AccessFlags, Gid, Uid, faccessat, fchownat, symlinkat};

use crate::log::{LOG_DEBUG, LOG_ERR};
use crate::path_util::path_join;
use crate::umask_util::UmaskGuard;
use crate::user_util::{gid_is_valid, uid_is_valid};
use crate::{Errno, Result};

enum Kind {
    Directory(libc::mode_t),
    /// To the first of these that exists and, if a file is given, has it.
    Symlink(&'static [&'static str], Option<&'static str>),
}
use Kind::{Directory, Symlink};

#[derive(Clone, Copy, PartialEq, Eq)]
enum When {
    Always,
    IgnoreOnFailure,
    /// If this one is missing the file system counts as empty.
    EmptyMarker,
    /// Only on an empty file system, for which the marker comes earlier in the table.
    #[allow(dead_code)]
    EmptyOnly,
}

// There is no /tmp/ here, as its mode depends on whether something will be mounted there.
const TABLE: &[(&str, Kind, When)] = &[
    ("bin", Symlink(&["usr/bin"], None), When::EmptyMarker),
    ("lib", Symlink(&["usr/lib"], None), When::EmptyMarker),
    ("root", Directory(0o750), When::IgnoreOnFailure),
    ("sbin", Symlink(&["usr/sbin"], None), When::EmptyMarker),
    ("usr", Directory(0o755), When::Always),
    ("var", Directory(0o755), When::Always),
    ("etc", Directory(0o755), When::Always),
    ("proc", Directory(0o555), When::IgnoreOnFailure),
    ("sys", Directory(0o555), When::IgnoreOnFailure),
    ("dev", Directory(0o555), When::IgnoreOnFailure),
    ("run", Directory(0o555), When::IgnoreOnFailure),
    // Where programs of the architecture expect the dynamic loader. Where distributions disagree on
    // that, the symlink is only created if nobody seems to have decided it yet.
    #[cfg(target_arch = "x86_64")]
    (
        "lib64",
        Symlink(&["usr/lib64", "usr/lib"], Some("ld-linux-x86-64.so.2")),
        When::Always,
    ),
    #[cfg(target_arch = "aarch64")]
    (
        "lib64",
        Symlink(&["usr/lib64", "usr/lib"], Some("ld-linux-aarch64.so.1")),
        When::EmptyOnly,
    ),
    #[cfg(target_arch = "riscv64")]
    (
        "lib64",
        Symlink(
            &["usr/lib64", "usr/lib"],
            Some("ld-linux-riscv64-lp64d.so.1"),
        ),
        When::EmptyOnly,
    ),
    #[cfg(target_arch = "loongarch64")]
    (
        "lib64",
        Symlink(
            &["usr/lib64", "usr/lib"],
            Some("ld-linux-loongarch-lp64d.so.1"),
        ),
        When::Always,
    ),
    #[cfg(all(target_arch = "powerpc64", target_endian = "little"))]
    (
        "lib64",
        Symlink(&["usr/lib64", "usr/lib"], Some("ld64.so.2")),
        When::Always,
    ),
    #[cfg(target_arch = "s390x")]
    (
        "lib64",
        Symlink(&["usr/lib64", "usr/lib"], Some("ld-lsb-s390x.so.3")),
        When::EmptyOnly,
    ),
];

/// `root` is only for messages.
pub fn base_filesystem_create_fd(
    fd: BorrowedFd,
    root: &str,
    uid: libc::uid_t,
    gid: libc::gid_t,
) -> Result {
    let exists =
        |path: &str| faccessat(fd, path, AccessFlags::F_OK, AtFlags::AT_SYMLINK_NOFOLLOW).is_ok();
    let mut empty_fs = false;
    for (dir, kind, when) in TABLE {
        if (*when == When::EmptyOnly && !empty_fs) || exists(dir) {
            continue;
        }
        empty_fs |= *when == When::EmptyMarker;

        let r = match kind {
            Symlink(targets, file) => {
                let suitable =
                    |t: &&&str| exists(t) && file.is_none_or(|f| exists(&path_join(&[t, f])));
                let Some(target) = targets.iter().find(suitable) else {
                    continue;
                };
                symlinkat(*target, fd, *dir)
            }
            Directory(mode) => {
                let _umask = UmaskGuard::new(0);
                mkdirat(fd, *dir, Mode::from_bits_truncate(*mode))
            }
        };
        if let Err(e) = r {
            let ignore =
                matches!(e, Errno::EEXIST | Errno::EROFS) || *when == When::IgnoreOnFailure;
            log_full_errno!(
                if ignore { LOG_DEBUG } else { LOG_ERR },
                e,
                "Failed to create {root}/{dir}"
            );
            if ignore {
                continue;
            }
            return Err(e);
        }

        if uid_is_valid(uid) || gid_is_valid(gid) {
            let (uid, gid) = (
                uid_is_valid(uid).then(|| Uid::from_raw(uid)),
                gid_is_valid(gid).then(|| Gid::from_raw(gid)),
            );
            fchownat(fd, *dir, uid, gid, AtFlags::AT_SYMLINK_NOFOLLOW)
                .map_err(|e| log_error_errno!(e, "Failed to chown {root}/{dir}"))?;
        }
    }
    Ok(())
}

pub fn base_filesystem_create(root: &str, uid: libc::uid_t, gid: libc::gid_t) -> Result {
    let fd = open(root, OFlag::O_DIRECTORY | OFlag::O_CLOEXEC, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open root file system"))?;
    base_filesystem_create_fd(fd.as_fd(), root, uid, gid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rm_rf::{RemoveFlags, rm_rf};
    use crate::tmpfile_util::mkdtemp_malloc;
    use crate::user_util::{GID_INVALID, UID_INVALID};

    #[test]
    fn empty_and_with_usr() {
        for usr in [false, true] {
            let p = mkdtemp_malloc(None).unwrap();
            if usr {
                std::fs::create_dir_all(path_join(&[&p, "usr/bin"])).unwrap();
                std::fs::create_dir_all(path_join(&[&p, "usr/lib"])).unwrap();
                std::fs::write(path_join(&[&p, "usr/lib/ld-linux-x86-64.so.2"]), "").unwrap();
            }
            for _ in 0..2 {
                base_filesystem_create(&p, UID_INVALID, GID_INVALID).unwrap();
            }
            for dir in ["root", "usr", "var", "etc", "proc", "sys", "dev", "run"] {
                assert!(std::fs::metadata(path_join(&[&p, dir])).unwrap().is_dir());
            }
            let link = |l| {
                std::fs::read_link(path_join(&[&p, l]))
                    .ok()
                    .map(|t| t.to_str().unwrap().to_owned())
            };
            assert_eq!(link("bin"), usr.then(|| "usr/bin".into()));
            assert_eq!(link("sbin"), None);
            #[cfg(target_arch = "x86_64")]
            assert_eq!(link("lib64"), usr.then(|| "usr/lib".into()));
            rm_rf(&p, RemoveFlags::ROOT | RemoveFlags::PHYSICAL).unwrap();
        }
    }
}
