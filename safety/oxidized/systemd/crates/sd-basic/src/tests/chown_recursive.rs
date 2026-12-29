//! `src/test/test-chown-rec.c`

#[path = "fs_helpers.rs"]
mod helpers;

use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::symlink;

use nix::sys::stat::{SFlag, lstat, mknod};

use super::*;
use crate::errno::errno_is_not_supported;
use crate::xattr_util::{lgetxattr_malloc, xsetxattr_full};
use helpers::TempDir;

const ACL: [u8; 44] = [
    0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x07, 0x00, 0xff, 0xff, 0xff, 0xff, 0x02, 0x00, 0x07, 0x00,
    0x02, 0x00, 0x00, 0x00, 0x04, 0x00, 0x07, 0x00, 0xff, 0xff, 0xff, 0xff, 0x10, 0x00, 0x07, 0x00,
    0xff, 0xff, 0xff, 0xff, 0x20, 0x00, 0x05, 0x00, 0xff, 0xff, 0xff, 0xff,
];
const DEFAULT_ACL: [u8; 44] = [
    0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x07, 0x00, 0xff, 0xff, 0xff, 0xff, 0x04, 0x00, 0x07, 0x00,
    0xff, 0xff, 0xff, 0xff, 0x08, 0x00, 0x07, 0x00, 0x04, 0x00, 0x00, 0x00, 0x10, 0x00, 0x07, 0x00,
    0xff, 0xff, 0xff, 0xff, 0x20, 0x00, 0x05, 0x00, 0xff, 0xff, 0xff, 0xff,
];

fn has_acl(path: &str) -> bool {
    lgetxattr_malloc(path, "system.posix_acl_access").is_ok()
}

#[test]
fn chown_recursive() {
    if !nix::unistd::geteuid().is_root() {
        println!("not root, skipping");
        return;
    }
    let t = TempDir::new();
    // The type, the path and the mode. TempDir has given this thread a umask of its own.
    nix::sys::stat::umask(Mode::from_bits_truncate(0o022));
    let everything = Mode::from_bits_truncate(0o777);
    let entries = [
        (SFlag::S_IFDIR, t.p("/dir"), 0o755),
        (SFlag::S_IFLNK, t.p("/dir/symlink"), 0o777),
        (SFlag::S_IFREG, t.p("/dir/reg"), 0o755),
        (SFlag::S_IFSOCK, t.p("/dir/sock"), 0o755),
        (SFlag::S_IFIFO, t.p("/dir/fifo"), 0o755),
    ];
    for (kind, path, _) in &entries {
        match *kind {
            SFlag::S_IFDIR => nix::unistd::mkdir(path.as_str(), everything).unwrap(),
            SFlag::S_IFLNK => symlink("../../", path).unwrap(),
            kind => mknod(path.as_str(), kind, everything, 0).unwrap(),
        }
    }
    let check = |uid, gid, acl_mode: Option<u32>| {
        for (kind, path, mode) in &entries {
            let st = lstat(path.as_str()).unwrap();
            // The mask of the ACL is what the mode has for the group.
            let mode = acl_mode
                .filter(|_| *kind == SFlag::S_IFDIR)
                .unwrap_or(*mode);
            assert_eq!(st.st_mode, kind.bits() | mode, "{path}");
            assert_eq!((st.st_uid, st.st_gid), (uid, gid), "{path}");
        }
    };
    check(0, 0, None);
    assert!(entries.iter().all(|(_, path, _)| !has_acl(path)));

    let dir = File::open(&entries[0].1).unwrap();
    let set = |name, value| xsetxattr_full(dir.as_fd(), "", libc::AT_EMPTY_PATH, name, value, 0);
    match set("system.posix_acl_access", &ACL) {
        Err(e) if errno_is_not_supported(e) => {
            println!("no ACLs on {}, skipping", t.path);
            return;
        }
        r => r.unwrap(),
    }
    set("system.posix_acl_default", &DEFAULT_ACL).unwrap();
    check(0, 0, Some(0o775));
    assert!(has_acl(&entries[0].1));

    assert_eq!(path_chown_recursive(&t.path, 1, 2, 0o7777, false), Ok(true));
    check(1, 2, Some(0o775));
    assert!(entries.iter().all(|(_, path, _)| !has_acl(path)));
    assert_eq!(
        path_chown_recursive(&t.path, 1, 2, 0o7777, false),
        Ok(false)
    );
}
