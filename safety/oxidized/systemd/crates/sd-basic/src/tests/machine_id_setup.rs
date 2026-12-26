use super::*;
use crate::tmpfile_util::mkdtemp_malloc;

#[path = "in_child.rs"]
mod in_child;
use in_child::in_child;

const ID: Id128 = Id128::make("0102030405060708090a0b0c0d0e0f10");
const NO: MachineIdSetupFlags = MachineIdSetupFlags::empty();

struct Tree(String);

impl Tree {
    fn new() -> Self {
        Self(mkdtemp_malloc(None).unwrap())
    }

    fn path(&self, path: &str) -> String {
        format!("{}/{path}", self.0)
    }

    fn write(&self, path: &str, contents: &str) {
        let path = self.path(path);
        std::fs::create_dir_all(std::path::Path::new(&path).parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn machine_id(&self) -> String {
        std::fs::read_to_string(self.path("etc/machine-id")).unwrap()
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn of_another_root() {
    let t = Tree::new();
    let setup = |id| machine_id_setup(Some(&t.0), id, NO).unwrap();

    // A new one, that stays.
    let id = setup(Id128::NULL);
    assert_eq!(t.machine_id(), format!("{id}\n"));
    assert_eq!(setup(Id128::NULL), id);

    use std::os::unix::fs::PermissionsExt;
    let etc_machine_id = t.path("etc/machine-id");
    assert_eq!(
        std::fs::metadata(&etc_machine_id)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o444
    );
    std::fs::remove_file(&etc_machine_id).unwrap();

    for contents in ["", "uninitialized\n"] {
        t.write("etc/machine-id", contents);
        assert_eq!(setup(ID), ID);
        assert_eq!(t.machine_id(), format!("{ID}\n"));
    }
    t.write("etc/machine-id", "");
    t.write(
        "var/lib/dbus/machine-id",
        "1102030405060708090a0b0c0d0e0f10\n",
    );
    assert_eq!(
        setup(Id128::NULL).to_string(),
        "1102030405060708090a0b0c0d0e0f10"
    );

    machine_id_commit(Some(&t.0)).unwrap();
    std::fs::remove_file(etc_machine_id).unwrap();
    machine_id_commit(Some(&t.0)).unwrap();
}

/// Needs a mount namespace, and gets it from a user namespace.
#[test]
fn transient() {
    in_child(|| {
        let (uid, gid) = (nix::unistd::getuid(), nix::unistd::getgid());
        // SAFETY: plain system call.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } < 0 {
            return;
        }
        std::fs::write("/proc/self/setgroups", "deny").unwrap();
        std::fs::write("/proc/self/uid_map", format!("0 {uid} 1")).unwrap();
        std::fs::write("/proc/self/gid_map", format!("0 {gid} 1")).unwrap();

        let t = Tree::new();
        std::fs::create_dir(t.path("run")).unwrap();
        let none = None::<&str>;
        if nix::mount::mount(
            Some("tmpfs"),
            t.path("run").as_str(),
            Some("tmpfs"),
            MsFlags::empty(),
            none,
        )
        .is_err()
        {
            return;
        }
        let id = machine_id_setup(Some(&t.0), ID, MachineIdSetupFlags::FORCE_TRANSIENT).unwrap();
        assert_eq!(id, ID);
        assert_eq!(t.machine_id(), format!("{ID}\n"));
        assert_eq!(
            std::fs::read_to_string(t.path("run/machine-id")).unwrap(),
            format!("{ID}\n")
        );
        let etc = nix::fcntl::open(
            t.path("etc/machine-id").as_str(),
            OFlag::O_PATH,
            Mode::empty(),
        )
        .unwrap();
        assert_eq!(is_mount_point_at(etc.as_fd(), "", 0), Ok(true));
        assert_eq!(machine_id_setup(Some(&t.0), Id128::NULL, NO), Ok(ID));

        machine_id_commit(Some(&t.0)).unwrap();
        let etc = nix::fcntl::open(
            t.path("etc/machine-id").as_str(),
            OFlag::O_PATH,
            Mode::empty(),
        )
        .unwrap();
        assert_eq!(is_mount_point_at(etc.as_fd(), "", 0), Ok(false));
        assert_eq!(t.machine_id(), format!("{ID}\n"));
        nix::mount::umount(t.path("run").as_str()).unwrap();
    });
}
