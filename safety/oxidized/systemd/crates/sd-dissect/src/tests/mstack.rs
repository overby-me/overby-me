use super::*;
use nix::mount::{MntFlags, umount2};
use sd_basic::fd_util::AT_FDCWD;
use std::path::PathBuf;

/// A directory with these subdirectories and files, that is removed in the end.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str, dirs: &[&str], files: &[&str]) -> Self {
        let path = std::env::temp_dir().join(format!("test-mstack-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        for d in dirs {
            std::fs::create_dir_all(path.join(d)).unwrap();
        }
        for f in files {
            std::fs::write(path.join(f), "").unwrap();
        }
        Self(path)
    }

    fn load(&self) -> Result<MStack> {
        mstack_load(self.0.to_str(), AT_FDCWD)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn summary(m: &MStack) -> Vec<String> {
    let one =
        |x: &MStackMount| format!("{} {} {} {}", x.mount_type, x.what, x.name(), x.image_type);
    m.mounts.iter().map(one).collect()
}

const DIRS: [&str; 10] = [
    "rw/data/check1",
    "layer@0/check2",
    "layer@0/zzz",
    "layer@0/yyy",
    "layer@1/check3",
    "layer@10",
    "layer@9",
    "bind@zzz/check4",
    "robind@yyy/check5",
    ".hidden",
];

#[test]
fn a_stack_of_layers() {
    let m = Dir::new("layers", &DIRS, &[]).load().unwrap();
    assert_eq!(
        summary(&m),
        [
            "layer layer@0 0 directory",
            "layer layer@1 1 directory",
            "layer layer@9 9 directory",
            "layer layer@10 10 directory",
            "rw rw rw directory",
            "bind bind@zzz /zzz directory",
            "robind robind@yyy /yyy directory",
        ]
    );
    assert!(m.has_overlayfs && !m.has_tmpfs_root && m.root_mount.is_none());
    assert!(!mstack_is_read_only(&m));
    assert_eq!(mstack_is_foreign_uid_owned(&m), Ok(false));
}

#[test]
fn what_is_not_needed_is_simplified() {
    // One layer is a bind mount.
    let m = Dir::new("one", &["layer@x"], &[]).load().unwrap();
    assert_eq!(summary(&m), ["robind layer@x x directory"]);
    assert!(!m.has_overlayfs && m.root_mount == Some(0) && mstack_is_read_only(&m));
    // Of /usr/ if there is a root next to it.
    let m = Dir::new("usr", &["rw/usr", "root"], &[]).load().unwrap();
    assert_eq!(
        summary(&m),
        ["root root root directory", "bind rw/usr /usr directory"]
    );
    assert_eq!(m.root_mount, Some(0));
    // A bind mount on the root hides everything.
    let m = Dir::new("hidden", &["layer@1", "layer@2", "root", "bind@-"], &[])
        .load()
        .unwrap();
    assert_eq!(summary(&m), ["bind bind@- / directory"]);
    assert_eq!(m.root_mount, Some(0));
    // Without anything for the root it is a tmpfs.
    let m = Dir::new("tmpfs", &["bind@usr"], &[]).load().unwrap();
    assert!(m.has_tmpfs_root && !mstack_is_read_only(&m));
}

#[test]
fn versions_and_images() {
    let d = Dir::new(
        "versions",
        &["layer@a.v/a_1", "layer@a.v/a_2", "layer@b.raw.v", "layer@c"],
        &["layer@d.raw"],
    );
    for v in ["b_7.raw", "b_10.raw"] {
        std::fs::write(d.0.join("layer@b.raw.v").join(format!("layer@{v}")), "").unwrap();
    }
    std::fs::rename(d.0.join("layer@a.v/a_1"), d.0.join("layer@a.v/layer@a_1")).unwrap();
    std::fs::rename(d.0.join("layer@a.v/a_2"), d.0.join("layer@a.v/layer@a_2")).unwrap();
    let m = d.load().unwrap();
    let l = summary(&m);
    assert!(
        l[0].contains("layer@a_2") && l[0].ends_with(" a directory"),
        "{l:?}"
    );
    assert!(
        l[1].contains("layer@b_10.raw") && l[1].ends_with(" b raw"),
        "{l:?}"
    );
    assert_eq!(
        l[2..],
        ["layer layer@c c directory", "layer layer@d.raw d raw"]
    );
}

#[test]
fn invalid_entries() {
    let errno = |name, dirs: &[&str], files: &[&str]| Dir::new(name, dirs, files).load().err();
    assert_eq!(
        errno("dup", &["layer@a"], &["layer@a.raw"]),
        Some(Errno::ENOTUNIQ)
    );
    assert_eq!(
        errno("dupbind", &["bind@a", "robind@a"], &[]),
        Some(Errno::ENOTUNIQ)
    );
    assert_eq!(errno("suffix", &[], &["layer@a"]), Some(Errno::EBADMSG));
    assert_eq!(errno("unknown", &["whatever"], &[]), Some(Errno::EBADMSG));
    assert_eq!(errno("empty", &["layer@"], &[]), Some(Errno::EBADMSG));
}

/// The part of upstream's test that needs privileges. Those in a user namespace of our own are enough.
#[test]
fn attached() {
    let d = Dir::new("attached", &DIRS, &[]);
    std::fs::write(d.0.join("rw/data/file"), "x").unwrap();
    let temp = Dir::new("temporary", &[], &[]);
    let target = Dir::new("where", &[], &[]);
    let (uid, gid) = (nix::unistd::getuid(), nix::unistd::getgid());
    let flags = ForkFlags::DEATHSIG_SIGTERM | ForkFlags::WAIT;
    let r = pidref_safe_fork("(mstack-test)", flags).unwrap();
    if let ForkResult::Child(_) = r {
        let run = || -> std::result::Result<(), Box<dyn std::error::Error>> {
            use nix::sched::{CloneFlags, unshare};
            if !uid.is_root() {
                unshare(CloneFlags::CLONE_NEWUSER)?;
                std::fs::write("/proc/self/setgroups", "deny")?;
                std::fs::write("/proc/self/uid_map", format!("0 {uid} 1"))?;
                std::fs::write("/proc/self/gid_map", format!("0 {gid} 1"))?;
            }
            unshare(CloneFlags::CLONE_NEWNS)?;
            let slave = nix::mount::MsFlags::MS_SLAVE | nix::mount::MsFlags::MS_REC;
            nix::mount::mount(None::<&str>, "/", None::<&str>, slave, None::<&str>)?;

            let mut m = d.load()?;
            mstack_open_images(&mut m, None, None, None, None, MStackFlags::empty())?;
            mstack_make_mounts(&mut m, temp.0.to_str().unwrap(), MStackFlags::empty())?;
            let w = target.0.to_str().unwrap();
            drop(mstack_bind_mounts(
                &mut m,
                Some(w),
                None,
                MStackFlags::empty(),
            )?);
            for p in ["check1", "check2", "check3", "zzz/check4", "yyy/check5"] {
                assert!(target.0.join(p).is_dir(), "{p}");
            }
            assert_eq!(std::fs::read_to_string(target.0.join("file"))?, "x");
            std::fs::write(target.0.join("new"), "")?;
            for p in [target.0.join("zzz"), target.0.join("yyy"), target.0.clone()] {
                umount2(&p, MntFlags::MNT_DETACH)?;
            }
            assert!(d.0.join("rw/data/new").exists());
            Ok(())
        };
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
        if !matches!(ok, Ok(Ok(()))) {
            eprintln!("{ok:?}");
        }
        // SAFETY: ends the child without the test harness of the parent.
        unsafe { libc::_exit(if matches!(ok, Ok(Ok(()))) { 0 } else { 1 }) }
    }
}
