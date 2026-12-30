//! `src/nsresourced/test-userns-restrict.c`: what the BPF programs allow and refuse. They concern the whole system, so these
//! tests only run as root in a virtual machine.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::time::{Duration, Instant};

use nix::fcntl::{AtFlags, OFlag, RenameFlags, open, openat, renameat2};
use nix::mount::{MsFlags, mount, umount};
use nix::sched::{CloneFlags, setns, unshare};
use nix::sys::eventfd::{EfdFlags, EventFd};
use nix::sys::stat::{Mode, fstat, fstatat, mkdirat};
use nix::unistd::{AccessFlags, Gid, Uid, access, chown, fchown, fchownat, mkdir};
use sd_basic::btrfs_util::{btrfs_subvol_make, btrfs_subvol_remove_at};
use sd_basic::cgroup_util::{cg_create, cg_path_open, cg_pid_get_path_shifted, cg_trim};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::filesystems::BTRFS_SUPER_MAGIC;
use sd_basic::fs_util::link_fd;
use sd_basic::missing_syscall::{
    FSCONFIG_CMD_CREATE, FSMOUNT_CLOEXEC, FSOPEN_CLOEXEC, MountAttr, fsconfig_cmd, fsmount, fsopen,
    mount_setattr, move_mount, open_tree,
};
use sd_basic::namespace_util::{NamespaceFds, namespace_enter, userns_acquire};
use sd_basic::pidref::PidRef;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork, pidref_wait_for_terminate_and_check,
};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::stat_util::fd_is_fs_type;
use sd_basic::tmpfile_util::mkdtemp_malloc;
use sd_basic::uid_classification::CONTAINER_UID_MIN;
use sd_basic::{Errno, Result};
use sd_bpf::bpf_ringbuf::RingBuffer;

use nsresourced::userns_restrict::{UsernsRestrictBpf, userns_restrict_install};

#[path = "userns_restrict/oracle.rs"]
mod oracle;

const REASON: &str = "this kernel runs without the BPF LSM, nothing can be tested";

fn install() -> UsernsRestrictBpf {
    sd_basic::log::log_setup();
    let mut bpf = userns_restrict_install(false).expect(REASON);
    bpf.attach(false).expect(REASON);
    bpf
}

struct TempDir(String);

impl TempDir {
    fn new(template: Option<&str>) -> Self {
        Self(mkdtemp_malloc(template).unwrap())
    }

    fn join(&self, name: &str) -> String {
        format!("{}/{name}", self.0)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = umount(self.0.as_str());
        let _ = rm_rf(
            &self.0,
            RemoveFlags::ROOT | RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME,
        );
    }
}

/// Runs in a child, whose failed assertions are failures of the test.
fn child(name: &str, f: impl FnOnce()) -> PidRef {
    match pidref_safe_fork(name, ForkFlags::DEATHSIG_SIGKILL | ForkFlags::LOG).unwrap() {
        ForkResult::Parent(pidref) => pidref,
        ForkResult::Child(_) => {
            let ok = catch_unwind(AssertUnwindSafe(f)).is_ok();
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe { libc::_exit(i32::from(!ok)) }
        }
    }
}

fn wait(name: &str, pidref: &PidRef) {
    assert_eq!(
        pidref_wait_for_terminate_and_check(Some(name), pidref, WaitFlags::LOG),
        Ok(0),
        "{name}"
    );
}

fn enter_userns(userns_fd: &OwnedFd) {
    namespace_enter(NamespaceFds {
        userns: Some(userns_fd.as_fd()),
        ..Default::default()
    })
    .unwrap();
}

fn new_mount_namespace() {
    unshare(CloneFlags::CLONE_NEWNS).unwrap();
}

fn make_tmpfs_fsmount() -> OwnedFd {
    let fs = fsopen("tmpfs", FSOPEN_CLOEXEC).unwrap();
    fsconfig_cmd(fs.as_fd(), FSCONFIG_CMD_CREATE).unwrap();
    fsmount(fs.as_fd(), FSMOUNT_CLOEXEC, 0).unwrap()
}

fn idmap(mount_fd: &OwnedFd, userns_fd: &OwnedFd) {
    let attr = MountAttr {
        attr_set: libc::MOUNT_ATTR_IDMAP,
        userns_fd: userns_fd.as_raw_fd() as u64,
        ..Default::default()
    };
    mount_setattr(mount_fd.as_fd(), "", libc::AT_EMPTY_PATH as u32, &attr).unwrap();
}

/// Like what mountfsd gives to clients: our transient UID is 0 on disk, so nothing that is used again is recorded.
fn make_idmapped_tmpfs_fsmount(userns_fd: &OwnedFd) -> OwnedFd {
    let mount_fd = make_tmpfs_fsmount();
    idmap(&mount_fd, userns_fd);
    mount_fd
}

fn userns(setgroups_deny: bool) -> OwnedFd {
    let map = format!("0 {CONTAINER_UID_MIN} 1");
    userns_acquire(&map, &map, setgroups_deny).unwrap()
}

fn mode(m: u32) -> Mode {
    Mode::from_bits_truncate(m)
}

fn owner() -> (Option<Uid>, Option<Gid>) {
    (
        Some(Uid::from_raw(CONTAINER_UID_MIN)),
        Some(Gid::from_raw(CONTAINER_UID_MIN)),
    )
}

fn chown_transient(path: &str) {
    let (uid, gid) = owner();
    chown(path, uid, gid).unwrap();
}

fn create(dir: BorrowedFd<'_>, name: &str) -> Result<OwnedFd> {
    openat(
        dir,
        name,
        OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_CLOEXEC,
        mode(0o666),
    )
}

fn create_path(path: &str) -> Result<OwnedFd> {
    open(
        path,
        OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_CLOEXEC,
        mode(0o666),
    )
}

fn tmpfile(dir: BorrowedFd<'_>, extra: OFlag) -> Result<OwnedFd> {
    openat(
        dir,
        ".",
        OFlag::O_TMPFILE | OFlag::O_RDWR | OFlag::O_CLOEXEC | extra,
        mode(0o666),
    )
}

/// To the group that is root inside of the user namespace.
fn chgrp(dir: BorrowedFd<'_>, name: &str, flags: AtFlags) -> Result {
    fchownat(dir, name, None, Some(Gid::from_raw(0)), flags)
}

fn whiteout(dir: BorrowedFd<'_>, old: &str, new: &str) -> Result {
    renameat2(dir, old, dir, new, RenameFlags::RENAME_WHITEOUT)
}

const REFUSED: Result = Err(Errno::EPERM);

#[test]
#[ignore = "needs root and a kernel of its own"]
fn userns_restrict() {
    let bpf = install();
    let t = TempDir::new(None);
    // Or we would be refused for lack of permissions, before the programs are asked.
    chown_transient(&t.0);
    let host = open(
        t.0.as_str(),
        OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    let host_tmpfs = make_tmpfs_fsmount();
    let have_tmpfile = match tmpfile(host.as_fd(), OFlag::empty()) {
        Ok(_) => true,
        Err(e) => {
            assert_eq!(e, Errno::EOPNOTSUPP);
            eprintln!("O_TMPFILE is not supported here, skipping host directory checks.");
            false
        }
    };
    // The client cannot make this one itself.
    create(host.as_fd(), "white").unwrap();

    let userns_fd = userns(true);
    let idmapped_tmpfs = make_idmapped_tmpfs_fsmount(&userns_fd);
    bpf.register_by_fd(userns_fd.as_fd()).unwrap();

    let pidref = child("(test)", || {
        let (host, host_tmpfs, idmapped) =
            (host.as_fd(), host_tmpfs.as_fd(), idmapped_tmpfs.as_fd());
        enter_userns(&userns_fd);
        new_mount_namespace();
        // Dies together with our user namespace.
        let private = make_tmpfs_fsmount();
        let private = private.as_fd();

        // Our transient UID would be recorded on these two.
        for dir in [host, host_tmpfs] {
            assert_eq!(create(dir, "test").map(drop), REFUSED);
            assert_eq!(mkdirat(dir, "test2", mode(0o666)), REFUSED);
        }
        for dir in [private, idmapped] {
            create(dir, "yyy").unwrap();
            mkdirat(dir, "yyy2", mode(0o666)).unwrap();
        }

        // The hook is called even if nothing would change. It gets the ID that ends up on disk.
        assert_eq!(chgrp(host, "", AtFlags::AT_EMPTY_PATH), REFUSED);
        chgrp(private, "yyy", AtFlags::empty()).unwrap();
        chgrp(idmapped, "yyy", AtFlags::empty()).unwrap();

        for dir in [host, host_tmpfs]
            .into_iter()
            .skip(usize::from(!have_tmpfile))
        {
            assert_eq!(tmpfile(dir, OFlag::empty()).map(drop), REFUSED);
            assert_eq!(tmpfile(dir, OFlag::O_EXCL).map(drop), REFUSED);
        }
        for dir in [private, idmapped] {
            let f = tmpfile(dir, OFlag::empty()).unwrap();
            link_fd(f.as_fd(), dir, "ccc").unwrap();
            tmpfile(dir, OFlag::O_EXCL).unwrap();
        }

        // It would leave a whiteout that belongs to us.
        assert_eq!(whiteout(host, "white", "white2"), REFUSED);
        whiteout(private, "ccc", "ccc2").unwrap();
        whiteout(idmapped, "ccc", "ccc2").unwrap();

        // A new mount namespace has clones of all mounts, which belong to our user namespace. A path leads to the clone,
        // a descriptor that was opened before to the original.
        new_mount_namespace();
        assert_eq!(create_path(&t.join("newns")).map(drop), REFUSED);
        assert_eq!(mkdir(t.join("newns2").as_str(), mode(0o666)), REFUSED);
        assert_eq!(create(host, "newns3").map(drop), REFUSED);
        assert_eq!(create(host_tmpfs, "newns4").map(drop), REFUSED);
        if have_tmpfile {
            let flags = OFlag::O_TMPFILE | OFlag::O_RDWR | OFlag::O_CLOEXEC;
            assert_eq!(open(t.0.as_str(), flags, mode(0o666)).map(drop), REFUSED);
        }
        assert_eq!(chgrp(AT_FDCWD, &t.0, AtFlags::empty()), REFUSED);

        // One more user namespace, that is in none of the maps.
        unshare(CloneFlags::CLONE_NEWUSER).unwrap();
        assert_eq!(create_path(&t.join("newuser")).map(drop), REFUSED);
        assert_eq!(mkdir(t.join("newuser2").as_str(), mode(0o666)), REFUSED);
        assert_eq!(create(host, "newuser3").map(drop), REFUSED);
        assert_eq!(create(host_tmpfs, "newuser4").map(drop), REFUSED);
        assert_eq!(tmpfile(host_tmpfs, OFlag::empty()).map(drop), REFUSED);
        create(private, "aaa").unwrap();
        create(idmapped, "bbb").unwrap();
    });
    wait("(test)", &pidref);
}

/// `struct btrfs_ioctl_vol_args`, and the second version, which has the name elsewhere.
fn subvol_create(dir: BorrowedFd<'_>, name: &str, v2: bool) -> Result {
    let (request, offset) = if v2 {
        (0x5000_9418u32, 56)
    } else {
        (0x5000_940e, 8)
    };
    let mut args = [0u8; 4096];
    args[offset..offset + name.len()].copy_from_slice(name.as_bytes());
    // SAFETY: both structures have 4096 bytes.
    Errno::result(unsafe { libc::ioctl(dir.as_raw_fd(), request as _, args.as_ptr()) }).map(drop)
}

#[test]
#[ignore = "needs root and a kernel of its own"]
fn userns_restrict_btrfs() {
    let bpf = install();
    let t = TempDir::new(Some("/var/tmp/test-userns-restrict-btrfs.XXXXXX"));
    let dir_fd = open(
        t.0.as_str(),
        OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    if !fd_is_fs_type(dir_fd.as_fd(), BTRFS_SUPER_MAGIC).unwrap() {
        eprintln!("SKIPPED: Temporary directory is not on Btrfs");
        return;
    }
    let subdir = |name: &str| {
        mkdirat(&dir_fd, name, mode(0o700)).unwrap();
        openat(
            &dir_fd,
            name,
            OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .unwrap()
    };
    let (host, mapped) = (subdir("host"), subdir("mapped"));
    let (uid, gid) = owner();
    fchown(&host, uid, gid).unwrap();
    btrfs_subvol_make(host.as_fd(), "probe").unwrap();
    btrfs_subvol_remove_at(host.as_fd(), "probe", Default::default()).unwrap();

    let userns_fd = userns(true);
    let flags = libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC | libc::AT_EMPTY_PATH as u32;
    let mount_fd = open_tree(mapped.as_fd(), "", flags).unwrap();
    idmap(&mount_fd, &userns_fd);
    let reopen = |fd: &OwnedFd| {
        openat(
            fd,
            ".",
            OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .unwrap()
    };
    let idmapped = reopen(&mount_fd);
    let tmpfs = reopen(&make_tmpfs_fsmount());
    bpf.register_by_fd(userns_fd.as_fd()).unwrap();

    let pidref = child("(btrfs)", || {
        enter_userns(&userns_fd);
        new_mount_namespace();
        for (name, v2) in [("legacy", false), ("modern", true)] {
            assert_eq!(subvol_create(host.as_fd(), name, v2), REFUSED);
            subvol_create(idmapped.as_fd(), name, v2).unwrap();
            // Not one of its own ioctls, so that is not for us to decide.
            assert_eq!(subvol_create(tmpfs.as_fd(), name, v2), Err(Errno::ENOTTY));
        }
        unshare(CloneFlags::CLONE_NEWUSER).unwrap();
        assert_eq!(subvol_create(host.as_fd(), "legacy", false), REFUSED);
        assert_eq!(subvol_create(host.as_fd(), "modern", true), REFUSED);
    });
    wait("(btrfs)", &pidref);

    for name in ["legacy", "modern"] {
        let st = fstatat(&mapped, name, AtFlags::empty()).unwrap();
        assert_eq!((st.st_uid, st.st_gid), (0, 0));
    }
    bpf.reset_by_inode(fstat(&userns_fd).unwrap().st_ino)
        .unwrap();
}

fn mount_overlay(target: &str, flags: MsFlags, options: &str) -> Result {
    mount(
        Some("overlay"),
        target,
        Some("overlay"),
        flags,
        Some(options),
    )
}

fn attach(mount_fd: &OwnedFd) -> TempDir {
    let t = TempDir::new(None);
    move_mount(
        mount_fd.as_fd(),
        "",
        AT_FDCWD,
        &t.0,
        libc::MOVE_MOUNT_F_EMPTY_PATH,
    )
    .unwrap();
    t
}

/// The upper layer is what counts, when the file system is mounted.
#[test]
#[ignore = "needs root and a kernel of its own"]
fn userns_restrict_overlayfs() {
    let bpf = install();
    let t = TempDir::new(None);
    chown_transient(&t.0);
    let userns_fd = userns(true);
    bpf.register_by_fd(userns_fd.as_fd()).unwrap();

    // Layers that outlive the user namespace. The client could not make them itself.
    let th = TempDir::new(None);
    chown_transient(&th.0);
    for name in ["lower", "upper", "work", "merged"] {
        mkdir(th.join(name).as_str(), mode(0o755)).unwrap();
        chown_transient(&th.join(name));
    }
    // One that outlives it, too, but transient IDs are not transient on its disk.
    let ti = attach(&make_idmapped_tmpfs_fsmount(&userns_fd));

    // And one that has an idmapping, but one that keeps them. After that nobody can write to it any more.
    let bad_map = format!("{CONTAINER_UID_MIN} {CONTAINER_UID_MIN} 1");
    let bad_userns_fd = userns_acquire(&bad_map, &bad_map, false).unwrap();
    let bad_upper = make_tmpfs_fsmount();
    let (uid, gid) = owner();
    for name in ["upper", "work"] {
        mkdirat(&bad_upper, name, mode(0o755)).unwrap();
        fchownat(&bad_upper, name, uid, gid, AtFlags::empty()).unwrap();
    }
    idmap(&bad_upper, &bad_userns_fd);
    let tb = attach(&bad_upper);

    let pidref = child("(test-ovl)", || {
        enter_userns(&userns_fd);
        new_mount_namespace();
        mount(
            None::<&str>,
            "/",
            None::<&str>,
            MsFlags::MS_SLAVE | MsFlags::MS_REC,
            None::<&str>,
        )
        .unwrap();
        mount(
            Some("tmpfs"),
            t.0.as_str(),
            Some("tmpfs"),
            MsFlags::empty(),
            None::<&str>,
        )
        .unwrap();
        for name in ["lower", "lower2", "upper", "work", "merged"] {
            mkdir(t.join(name).as_str(), mode(0o755)).unwrap();
        }
        let (lower, merged) = (t.join("lower"), t.join("merged"));
        let rw = |lower: &str, layers: &TempDir| {
            format!(
                "lowerdir={lower},upperdir={},workdir={}",
                layers.join("upper"),
                layers.join("work")
            )
        };

        // Without an upper layer nothing can be recorded.
        let ro = format!("lowerdir={lower}:{}", t.join("lower2"));
        mount_overlay(&merged, MsFlags::MS_RDONLY, &ro).unwrap();
        umount(merged.as_str()).unwrap();

        // This one dies with us.
        mount_overlay(&merged, MsFlags::empty(), &rw(&lower, &t)).unwrap();
        let f = format!("{merged}/f");
        create_path(&f).unwrap();
        access(Path::new(&t.join("upper/f")), AccessFlags::F_OK).unwrap();
        chgrp(AT_FDCWD, &f, AtFlags::empty()).unwrap();
        umount(merged.as_str()).unwrap();

        // Read-only is no excuse, that can be changed later on.
        for flags in [MsFlags::empty(), MsFlags::MS_RDONLY] {
            let options = rw(&th.join("lower"), &th);
            assert_eq!(mount_overlay(&th.join("merged"), flags, &options), REFUSED);
        }

        for name in ["upper", "work"] {
            mkdir(ti.join(name).as_str(), mode(0o755)).unwrap();
        }
        mount_overlay(&merged, MsFlags::empty(), &rw(&lower, &ti)).unwrap();
        umount(merged.as_str()).unwrap();

        assert_eq!(
            mount_overlay(&merged, MsFlags::empty(), &rw(&lower, &tb)),
            REFUSED
        );
    });
    wait("(test-ovl)", &pidref);
}

#[test]
#[ignore = "needs root and a kernel of its own"]
fn userns_restrict_cgroupfs() {
    let bpf = install();
    let undelegated = format!(
        "{}/test-userns-restrict",
        cg_pid_get_path_shifted(0, None).unwrap()
    );
    let undelegated = undelegated.replace("//", "/");
    let delegated = format!("{undelegated}/delegated");
    let _ = cg_trim(&undelegated, true);
    cg_create(&undelegated).unwrap();
    cg_create(&delegated).unwrap();
    let (undelegated_fd, delegated_fd) = (
        cg_path_open(&undelegated).unwrap(),
        cg_path_open(&delegated).unwrap(),
    );
    let (uid, gid) = owner();
    fchown(&delegated_fd, uid, gid).unwrap();
    let userns_fd = userns(true);
    bpf.register_by_fd(userns_fd.as_fd()).unwrap();

    let pidref = child("(test-cgroup)", || {
        enter_userns(&userns_fd);
        mkdirat(&delegated_fd, "payload", mode(0o755)).unwrap();
        chgrp(delegated_fd.as_fd(), "payload", AtFlags::empty()).unwrap();
        // Refused, but not by us.
        assert_eq!(
            mkdirat(&undelegated_fd, "payload", mode(0o755)),
            Err(Errno::EACCES)
        );
    });
    wait("(test-cgroup)", &pidref);
    cg_trim(&undelegated, true).unwrap();
}

/// The kernel insists on the parent of the user namespace here.
fn write_child_mappings(pid: libc::pid_t, parent_userns_fd: &OwnedFd) {
    let pidref = child("(sd-write-map)", || {
        setns(parent_userns_fd, CloneFlags::CLONE_NEWUSER).unwrap();
        for file in ["uid_map", "gid_map"] {
            std::fs::write(format!("/proc/{pid}/{file}"), "0 0 1\n").unwrap();
        }
    });
    wait("(sd-write-map)", &pidref);
}

fn setgroups_none() -> Result {
    // SAFETY: an empty list needs no pointer.
    Errno::result(unsafe { libc::setgroups(0, std::ptr::null()) }).map(drop)
}

#[test]
#[ignore = "needs root and a kernel of its own"]
fn setgroups_deny() {
    let bpf = install();
    let (deny_userns_fd, allow_userns_fd) = (userns(false), userns(false));
    bpf.register_by_fd(deny_userns_fd.as_fd()).unwrap();
    bpf.setgroups_deny_by_fd(deny_userns_fd.as_fd()).unwrap();
    bpf.register_by_fd(allow_userns_fd.as_fd()).unwrap();

    for (userns_fd, expected) in [(&deny_userns_fd, REFUSED), (&allow_userns_fd, Ok(()))] {
        let [to_parent, to_child] =
            [(); 2].map(|()| EventFd::from_flags(EfdFlags::EFD_CLOEXEC).unwrap());
        let pidref = child("(test-setgroups)", || {
            enter_userns(userns_fd);
            assert_eq!(setgroups_none(), expected);
            // The same in another one below it, whose users are the same.
            unshare(CloneFlags::CLONE_NEWUSER).unwrap();
            to_parent.write(1).unwrap();
            to_child.read().unwrap();
            assert_eq!(setgroups_none(), expected);
        });
        to_parent.read().unwrap();
        write_child_mappings(pidref.pid, userns_fd);
        to_child.write(1).unwrap();
        wait("(test-setgroups)", &pidref);
    }
}

/// A message queue counts as a use of the user namespace that made it, and when that is gone we are told.
#[test]
#[ignore = "needs root and a kernel of its own"]
fn userns_mqueue_lifetime() {
    let bpf = install();
    let supervisor = child("(test-mqueue)", || {
        unshare(CloneFlags::CLONE_NEWIPC).unwrap();
        // SAFETY: all zero is a valid mq_attr, and the names are NUL-terminated.
        let (open_queue, unlink_queue) = unsafe {
            let mut attr: libc::mq_attr = std::mem::zeroed();
            attr.mq_maxmsg = 1;
            attr.mq_msgsize = 1;
            let open_queue = move |flags: i32| {
                let q = libc::mq_open(
                    c"/lifetime".as_ptr(),
                    flags | libc::O_RDONLY | libc::O_CLOEXEC,
                    0o600,
                    &attr,
                );
                Errno::result(q)
            };
            (open_queue, || {
                Errno::result(libc::mq_unlink(c"/lifetime".as_ptr()))
            })
        };
        let userns_fd = userns(true);
        let userns_inode = fstat(&userns_fd).unwrap().st_ino;
        let rb = RingBuffer::new(bpf.userns_ringbuf()).unwrap();
        rb.consume(|_| Ok(())).unwrap();
        let died = || {
            let mut died = false;
            rb.consume(|data| {
                assert_eq!(data.len(), 4);
                died |= u64::from(u32::from_ne_bytes(data.try_into().unwrap())) == userns_inode;
                Ok(())
            })
            .unwrap();
            died
        };
        // This map alone is enough to be told, and does not restrict anything else.
        bpf.setgroups_deny_by_fd(userns_fd.as_fd()).unwrap();
        let creator = child("(mqueue-creator)", || {
            enter_userns(&userns_fd);
            open_queue(libc::O_CREAT | libc::O_EXCL).unwrap();
        });
        wait("(mqueue-creator)", &creator);
        drop(userns_fd);

        let end = Instant::now() + Duration::from_secs(1);
        while Instant::now() < end {
            assert!(!died());
            std::thread::sleep(Duration::from_millis(100));
        }
        unlink_queue().unwrap();
        // The kernel takes its time.
        let end = Instant::now() + Duration::from_secs(30);
        while !died() {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(100));
        }
        bpf.reset_by_inode(userns_inode).unwrap();
    });
    wait("(test-mqueue)", &supervisor);
}

/// Not in upstream's test: the kernel keeps maps with more than 5 extents elsewhere, sorted once by each end.
#[test]
#[ignore = "needs root and a kernel of its own"]
fn maps_with_many_extents() {
    let bpf = install();
    let map = |inside: fn(u32) -> u32| -> String {
        (0..8)
            .map(|i| format!("{} {} 1\n", inside(i), CONTAINER_UID_MIN + 7 - i))
            .collect()
    };
    let acquire = |map: String| userns_acquire(&map, &map, true).unwrap();
    let userns_fd = acquire(map(|i| i));
    // One mount that turns all of our IDs into others, and one that keeps them.
    let harmless = make_idmapped_tmpfs_fsmount(&userns_fd);
    let harmful = make_idmapped_tmpfs_fsmount(&acquire(map(|i| CONTAINER_UID_MIN + 7 - i)));
    let plain = make_tmpfs_fsmount();
    bpf.register_by_fd(userns_fd.as_fd()).unwrap();

    let pidref = child("(test-extents)", || {
        enter_userns(&userns_fd);
        create(harmless.as_fd(), "file").unwrap();
        for dir in [&harmful, &plain] {
            assert_eq!(create(dir.as_fd(), "file").map(drop), REFUSED);
        }
        // The last extent, not only the first one.
        nix::unistd::setresuid(Uid::from_raw(7), Uid::from_raw(7), Uid::from_raw(7)).unwrap();
        assert_eq!(create(harmful.as_fd(), "file7").map(drop), REFUSED);
    });
    wait("(test-extents)", &pidref);
    let st = fstatat(&harmless, "file", AtFlags::empty()).unwrap();
    assert_eq!(
        (st.st_uid, st.st_gid),
        (CONTAINER_UID_MIN + 7, CONTAINER_UID_MIN + 7)
    );
}
