use super::*;
use crate::fs_util::{XOpenFlags, var_tmp_dir, xopenat_full};
use crate::stat_util::{MODE_INVALID, path_is_fs_type};
use crate::tmpfile_util::tempfn_random;
use helpers::TempDir;

#[path = "fs_helpers.rs"]
mod helpers;

use BtrfsRemoveFlags as R;
use BtrfsSnapshotFlags as F;

/// A subvolume on btrfs, removed when dropped.
struct TestSubvol {
    fd: OwnedFd,
    path: String,
}

impl TestSubvol {
    /// `None` unless /var/tmp is on btrfs, which skips the rest of the test.
    fn new() -> Option<Self> {
        let var_tmp = var_tmp_dir().unwrap();
        if !path_is_fs_type(&var_tmp, BTRFS_SUPER_MAGIC).unwrap() {
            eprintln!("skipped, {var_tmp} is not on btrfs");
            return None;
        }
        // The umask is set to create subvolumes, which must not affect other tests.
        nix::sched::unshare(nix::sched::CloneFlags::CLONE_FS).unwrap();
        let path = tempfn_random(&format!("{var_tmp}/test-btrfs"), None).unwrap();
        let flags = OFlag::O_DIRECTORY | OFlag::O_CREAT | OFlag::O_CLOEXEC;
        let fd = xopenat_full(AT_FDCWD, &path, flags, XOpenFlags::SUBVOLUME, MODE_INVALID).unwrap();
        assert_eq!(btrfs_is_subvol_fd(fd.as_fd()), Ok(true));
        Some(Self { fd, path })
    }

    fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.path)
    }

    fn exists(&self, rest: &str) -> bool {
        std::fs::symlink_metadata(self.p(rest)).is_ok()
    }

    /// Removing one that is not empty may need privileges. Then it has to be left writable.
    fn remove(&self, name: &str, flags: BtrfsRemoveFlags) {
        match btrfs_subvol_remove_at(self.fd(), name, flags) {
            Err(Errno::EPERM) => {
                assert_eq!(btrfs_is_subvol_at(self.fd(), name), Ok(true));
                std::fs::write(self.p(&format!("{name}/writable")), "").unwrap();
            }
            r => {
                r.unwrap();
                assert!(!self.exists(name));
            }
        }
    }
}

impl Drop for TestSubvol {
    fn drop(&mut self) {
        // Without privileges subvolumes are emptied from the bottom, for which they must be writable.
        fn clean(path: &std::path::Path) {
            let s = path.to_str().unwrap();
            if btrfs_is_subvol(s) == Ok(true) {
                let _ = btrfs_subvol_set_read_only_at(AT_FDCWD, s, false);
            }
            for e in std::fs::read_dir(path).into_iter().flatten().flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    clean(&e.path());
                } else {
                    let _ = std::fs::remove_file(e.path());
                }
            }
            let _ = std::fs::remove_dir(path);
        }
        clean(self.path.as_ref());
    }
}

#[test]
fn read_only_and_id() {
    let Some(t) = TestSubvol::new() else { return };
    assert_eq!(btrfs_subvol_get_read_only_fd(t.fd()), Ok(false));
    for read_only in [true, true, false] {
        btrfs_subvol_set_read_only_fd(t.fd(), read_only).unwrap();
        assert_eq!(btrfs_subvol_get_read_only_fd(t.fd()), Ok(read_only));
        assert_eq!(std::fs::write(t.p("file"), "").is_err(), read_only);
    }
    std::fs::create_dir(t.p("dir")).unwrap();
    assert_eq!(btrfs_is_subvol(&t.p("dir")), Ok(false));
    assert_eq!(
        btrfs_subvol_set_read_only_at(t.fd(), "dir", true),
        Err(Errno::EINVAL)
    );
    btrfs_subvol_make(t.fd(), "sub").unwrap();
    let id =
        |name| btrfs_subvol_get_id_fd(open_subdirectory(t.fd(), name).unwrap().as_fd()).unwrap();
    assert_eq!(id("dir"), id("."));
    assert_ne!(id("sub"), id("."));
    // The device may be hidden from us, but it is btrfs.
    assert_ne!(btrfs_get_block_device(&t.path), Err(Errno::ENOTTY));
    assert_eq!(btrfs_get_block_device("/proc"), Err(Errno::ENOTTY));
}

#[test]
fn subvol() {
    let Some(t) = TestSubvol::new() else { return };
    let snapshot = |to, flags| btrfs_subvol_snapshot_at(t.fd(), "test1", t.fd(), to, flags);
    let read_only = |name: &str| {
        btrfs_subvol_get_read_only_fd(open_subdirectory(t.fd(), name).unwrap().as_fd())
    };
    btrfs_subvol_make(t.fd(), "test1").unwrap();
    std::fs::write(t.p("test1/file"), "ljsadhfljasdkfhlkjdsfha").unwrap();
    assert!(snapshot("test2", F::empty()).unwrap().is_none());
    assert!(snapshot("test3", F::READ_ONLY).unwrap().is_none());
    assert_eq!(
        (read_only("test2"), read_only("test3")),
        (Ok(false), Ok(true))
    );
    let locked = snapshot("test4", F::LOCK_BSD).unwrap();
    assert!(locked.is_some());
    let lock = xopenat_lock(
        t.fd(),
        "test4",
        OFlag::empty(),
        LockType::Bsd,
        libc::LOCK_EX | libc::LOCK_NB,
    );
    assert_eq!(lock.map(drop), Err(Errno::EAGAIN));
    assert_eq!(snapshot("test4", F::empty()).map(drop), Err(Errno::EEXIST));
    for name in ["test1", "test2", "test3", "test4"] {
        assert_eq!(btrfs_is_subvol_at(t.fd(), name), Ok(true));
        assert_eq!(
            std::fs::read_to_string(t.p(&format!("{name}/file"))).unwrap(),
            "ljsadhfljasdkfhlkjdsfha"
        );
    }
    for name in ["test1", "test2", "test3", "test4"] {
        t.remove(name, R::QUOTA);
    }
}

#[test]
fn removing_empty_and_other_things() {
    let Some(t) = TestSubvol::new() else { return };
    btrfs_subvol_make(t.fd(), "empty").unwrap();
    // This works for everybody.
    btrfs_subvol_remove_at(t.fd(), "empty", R::empty()).unwrap();
    assert!(!t.exists("empty"));
    std::fs::create_dir(t.p("dir")).unwrap();
    assert_eq!(
        btrfs_subvol_remove_at(t.fd(), "dir", R::empty()),
        Err(Errno::ENOTTY)
    );
    assert_eq!(
        btrfs_subvol_remove(&t.p("missing"), R::empty()),
        Err(Errno::ENOENT)
    );
    assert!(t.exists("dir"));
}

#[test]
fn fallback_copy() {
    let Some(t) = TestSubvol::new() else { return };
    std::fs::create_dir(t.p("src")).unwrap();
    std::fs::write(t.p("src/file1"), "hello").unwrap();
    std::fs::write(t.p("src/file2"), "world").unwrap();
    let snapshot = |to, flags| btrfs_subvol_snapshot_at(t.fd(), "src", t.fd(), to, flags);
    assert_eq!(snapshot("snap", F::empty()).map(drop), Err(Errno::EISDIR));
    assert!(!t.exists("snap"));
    assert!(
        snapshot("snap", F::READ_ONLY | F::FALLBACK_COPY | F::LOCK_BSD)
            .unwrap()
            .is_some()
    );
    assert_eq!(btrfs_is_subvol_at(t.fd(), "snap"), Ok(true));
    assert!(std::fs::write(t.p("snap/file1"), "").is_err());
    assert_eq!(std::fs::read_to_string(t.p("snap/file2")).unwrap(), "world");
    t.remove("snap", R::QUOTA);
}

/// Where there are no subvolumes, for which upstream has no test.
#[test]
fn fallback_directory() {
    helpers::in_mount_namespace(|| {
        let t = TempDir::new();
        let flags = nix::mount::MsFlags::empty();
        nix::mount::mount(
            Some("tmpfs"),
            t.path.as_str(),
            Some("tmpfs"),
            flags,
            None::<&str>,
        )
        .unwrap();
        std::fs::create_dir(t.p("/src")).unwrap();
        std::fs::write(t.p("/src/file"), "hello").unwrap();
        let dir = open_subdirectory(AT_FDCWD, &t.path).unwrap();
        let snapshot =
            |flags| btrfs_subvol_snapshot_at(dir.as_fd(), "src", dir.as_fd(), "copy", flags);
        assert!(snapshot(F::FALLBACK_COPY).is_err());
        assert!(!std::fs::exists(t.p("/copy")).unwrap());
        let flags = F::FALLBACK_COPY | F::FALLBACK_DIRECTORY | F::RECURSIVE | F::LOCK_BSD;
        assert!(snapshot(flags).unwrap().is_some());
        assert_eq!(std::fs::read_to_string(t.p("/copy/file")).unwrap(), "hello");
        drop(dir);
        nix::mount::umount(t.path.as_str()).unwrap();
    });
}

#[test]
fn recursive() {
    let Some(t) = TestSubvol::new() else { return };
    for (name, subvolume) in [
        ("rec", true),
        ("rec/sv2", true),
        ("rec/sv3", true),
        ("rec/sv3/sub", true),
        ("rec/dir", false),
        ("rec/dir/sv4", true),
        ("rec/dir/sv4/dir", false),
        ("rec/dir/sv4/dir/sv5", true),
        ("rec/mnt", false),
    ] {
        if subvolume {
            btrfs_subvol_make(t.fd(), name).unwrap();
        } else {
            std::fs::create_dir(t.p(name)).unwrap();
        }
    }
    std::fs::write(t.p("rec/dir/sv4/dir/sv5/file"), "deep").unwrap();
    let rec = open_subdirectory(t.fd(), "rec").unwrap();
    let mut children: Vec<_> = child_subvolumes(rec.as_fd())
        .unwrap()
        .into_iter()
        .map(|c| child_subvolume_path(rec.as_fd(), c).unwrap())
        .map(|(path, name)| path_join(&[&path, &name]))
        .collect();
    children.sort();
    assert_eq!(children, ["dir/sv4", "sv2", "sv3"]);

    for (to, flags) in [
        ("rec-snap", F::RECURSIVE),
        ("rec-ro", F::RECURSIVE | F::READ_ONLY | F::QUOTA),
    ] {
        btrfs_subvol_snapshot_at(t.fd(), "rec", t.fd(), to, flags).unwrap();
        for name in [
            "",
            "/sv2",
            "/sv3",
            "/sv3/sub",
            "/dir/sv4",
            "/dir/sv4/dir/sv5",
        ] {
            let name = format!("{to}{name}");
            assert_eq!(btrfs_is_subvol_at(t.fd(), &name), Ok(true), "{name}");
            let fd = open_subdirectory(t.fd(), &name).unwrap();
            assert_eq!(
                btrfs_subvol_get_read_only_fd(fd.as_fd()),
                Ok(flags.contains(F::READ_ONLY)),
                "{name}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(t.p(&format!("{to}/dir/sv4/dir/sv5/file"))).unwrap(),
            "deep"
        );
    }
    for name in ["rec", "rec-snap", "rec-ro"] {
        t.remove(name, R::QUOTA | R::RECURSIVE);
    }
}

#[test]
fn qgroup_ids() {
    assert_eq!(btrfs_qgroupid_make(1, 256), Ok(0x1_0000_0000_0100));
    assert_eq!(btrfs_qgroupid_split(0x1_0000_0000_0100), (1, 256));
    assert_eq!(btrfs_qgroupid_make(0xffff, (1 << 48) - 1), Ok(u64::MAX));
    assert_eq!(btrfs_qgroupid_make(0x10000, 0), Err(Errno::EINVAL));
    assert_eq!(btrfs_qgroupid_make(0, 1 << 48), Err(Errno::EINVAL));
}

#[test]
fn info_and_quota() {
    let Some(v) = TestSubvol::new() else { return };
    let before = crate::time::now(libc::CLOCK_REALTIME);
    let info = btrfs_subvol_get_info_fd(v.fd()).unwrap();
    assert_eq!(info.subvol_id, btrfs_subvol_get_id_fd(v.fd()).unwrap());
    assert!(!info.read_only && !info.uuid.is_null() && info.parent_uuid.is_null());
    assert!(
        info.otime <= before + USEC_PER_SEC && info.otime + 3600 * USEC_PER_SEC > before,
        "{info:?}"
    );
    btrfs_subvol_set_read_only(&v.path, true).unwrap();
    assert!(btrfs_subvol_get_info_fd(v.fd()).unwrap().read_only);
    btrfs_subvol_set_read_only(&v.path, false).unwrap();

    // Without privileges, or without quotas.
    match btrfs_subvol_get_subtree_quota_fd(v.fd(), 0) {
        Ok(q) => assert!(q.referenced >= q.exclusive),
        Err(e) => assert!(matches!(e, Errno::EPERM | Errno::ENODATA), "{e}"),
    }
}

#[test]
fn not_btrfs() {
    let fd = open_directory("/proc").unwrap();
    assert_eq!(
        btrfs_subvol_get_info_fd(fd.as_fd()).err(),
        Some(Errno::ENOTTY)
    );
    assert_eq!(
        btrfs_subvol_get_subtree_quota_fd(fd.as_fd(), 0),
        Err(Errno::ENOTTY)
    );
    assert_eq!(btrfs_quota_enable("/proc", true), Err(Errno::ENOTTY));
}

#[test]
fn physical_offset_of_an_extent() {
    fn extent(kind: u8, compression: u8, logical: u64) -> Vec<u8> {
        let mut e = vec![0; 53];
        (e[16], e[20]) = (compression, kind);
        e[21..29].copy_from_slice(&logical.to_le_bytes());
        e
    }
    fn chunk(length: u64, profile: u64, stripes: &[u64]) -> Vec<u8> {
        let mut c = vec![0; 48 + 32 * stripes.len()];
        for (i, v) in [(0, length), (16, 0x10000), (24, 1 | profile)] {
            c[i..i + 8].copy_from_slice(&v.to_le_bytes());
        }
        c[44] = stripes.len() as u8;
        for (i, offset) in stripes.iter().enumerate() {
            c[48 + 32 * i + 8..][..8].copy_from_slice(&offset.to_le_bytes());
        }
        c
    }
    let chunks = [
        (0x100_0000, chunk(0x80_0000, 0, &[0x500_0000])),
        (0x200_0000, chunk(0x100_0000, 0, &[0x900_0000, 0xa00_0000])),
        (0x400_0000, chunk(0x100_0000, 1 << 4, &[0xb00_0000])),
    ];
    for (e, expected) in [
        (extent(1, 0, 0x100_0000), Ok(0x500_0000)),
        (extent(2, 0, 0x112_3000), Ok(0x512_3000)),
        // The third stripe is the second one on the first device.
        (extent(1, 0, 0x202_1000), Ok(0x901_1000)),
        (extent(1, 0, 0x201_1000), Ok(0xa00_1000)),
        (extent(1, 0, 0x180_0000), Err(Errno::EINVAL)),
        (extent(1, 0, 0xff_f000), Err(Errno::EINVAL)),
        (extent(1, 0, 0x400_0000), Err(Errno::EINVAL)),
        (extent(1, 0, 0), Err(Errno::EINVAL)),
        (extent(0, 0, 0x100_0000), Err(Errno::EINVAL)),
        (extent(1, 1, 0x100_0000), Err(Errno::EINVAL)),
        (Vec::new(), Err(Errno::EBADMSG)),
    ] {
        assert_eq!(extent_physical_offset(&e, &chunks), expected, "{e:x?}");
    }
}

/// The data has to be where the function says, on the device itself.
#[test]
#[ignore = "makes a file system on a loop device, for root in a VM"]
fn physical_offset_of_a_real_file() {
    fn run(program: &str, args: &[&str]) {
        let status = std::process::Command::new(program)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "{program} {args:?}");
    }
    let dir = TempDir::new();
    let (image, mount) = (format!("{}/image", dir.path), format!("{}/mount", dir.path));
    std::fs::File::create(&image)
        .unwrap()
        .set_len(256 << 20)
        .unwrap();
    std::fs::create_dir(&mount).unwrap();
    run("mkfs.btrfs", &["-q", &image]);
    run("mount", &["-o", "loop", &image, &mount]);

    let new_file = |name: &str, nocow: bool| {
        let f = std::fs::File::create_new(format!("{mount}/{name}")).unwrap();
        if nocow {
            crate::chattr_util::chattr_fd(f.as_fd(), FS_NOCOW_FL, FS_NOCOW_FL).unwrap();
        }
        f
    };
    let offset_of = |f: &std::fs::File| btrfs_get_file_physical_offset_fd(f.as_fd());
    assert_eq!(offset_of(&new_file("empty", true)), Err(Errno::ENODATA));
    assert_eq!(
        offset_of(&new_file("copied-on-write", false)),
        Err(Errno::EINVAL)
    );

    let mut seen = Vec::new();
    for i in 0..4u8 {
        use std::io::Write;
        let mut f = new_file(&format!("swap{i}"), true);
        f.write_all(&[b'A' + i; 1 << 20]).unwrap();
        f.sync_all().unwrap();
        seen.push(offset_of(&f).unwrap());
    }
    run("umount", &[&mount]);
    let data = std::fs::read(&image).unwrap();
    for (i, offset) in seen.iter().enumerate() {
        let (offset, marker) = (*offset as usize, b'A' + i as u8);
        assert!(
            data[offset..][..1 << 20].iter().all(|b| *b == marker),
            "file {i} at {offset:#x}"
        );
        assert_ne!(
            data[offset - 1],
            marker,
            "file {i} starts before {offset:#x}"
        );
    }
}
