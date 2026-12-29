use super::*;
use crate::config::SYSTEMD_BINARY_PATH;
use crate::fs_util::{SymlinkFlags, symlinkat_atomic_full_label};
use crate::label_util::{label_fix_full, mac_label_context_new};
use crate::mkdir::mkdirat_label;
use crate::socket_util::{SocketAddress, socket, socket_address_parse_unix};
use crate::xattr_util::getxattr_at_string;
use std::fs;

/// Upstream's test-selinux, which only wants the functions to survive, whatever the system is.
#[test]
fn everything_can_be_called() {
    assert_eq!(mac_selinux_use(), mac_selinux_use());
    mac_selinux_retest();
    let in_use = mac_selinux_use();
    // That labels cannot be read, or that others have a database open, is no failure of ours.
    let _ = mac_selinux_init();

    let label = mac_selinux_get_create_label_from_exe(SYSTEMD_BINARY_PATH);
    let fd = nix::sys::socket::socket(
        nix::sys::socket::AddressFamily::Inet,
        nix::sys::socket::SockType::Datagram,
        nix::sys::socket::SockFlag::SOCK_CLOEXEC,
        None,
    )
    .unwrap();
    let results = [
        mac_selinux_get_our_label(),
        label.clone(),
        mac_selinux_get_child_mls_label(fd.as_fd(), SYSTEMD_BINARY_PATH, label.ok().as_deref()),
        mac_selinux_get_peer_label(fd.as_fd()),
    ];
    if in_use {
        println!("SELinux is in use: {results:?}");
    } else {
        assert!(results.iter().all(|r| *r == Err(Errno::EOPNOTSUPP)));
    }

    let _ = mac_selinux_create_file_prepare(SYSTEMD_BINARY_PATH, 0o700, None);
    mac_selinux_create_file_clear();
    mac_selinux_maybe_reload();
    mac_selinux_finish();
}

#[test]
fn paths_below_a_root() {
    assert_eq!(
        strip_root_path("/root/etc/passwd", "/root"),
        Some("/etc/passwd")
    );
    assert_eq!(strip_root_path("/root", "/root"), Some("/"));
    assert_eq!(strip_root_path("/rootless", "/root"), None);
    assert_eq!(strip_root_path("/a//b/c", "/a"), Some("/b/c"));
}

struct Root(String);

impl Root {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("selinux-{:x}", crate::random_util::random_u64()));
        fs::create_dir(&dir).unwrap();
        Self(dir.to_str().unwrap().to_owned())
    }

    fn write(&self, path: &str, contents: &str) {
        let path = format!("{}/{path}", self.0);
        fs::create_dir_all(std::path::Path::new(&path).parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn policy(&self) -> Result<Option<String>> {
        let fd = fs::File::open(&self.0).unwrap();
        get_selinux_policy_root(fd.as_fd(), &self.0)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn policy_of_another_root() {
    let root = Root::new();
    assert_eq!(root.policy(), Ok(None));
    root.write("etc/selinux/config", "SELINUX=enforcing\n");
    assert_eq!(root.policy(), Ok(None));
    root.write("usr/lib/selinux/config", "SELINUXTYPE=../etc\n");
    assert_eq!(root.policy(), Err(Errno::EINVAL));
    root.write("usr/lib/selinux/config", "SELINUXTYPE=strict\n");
    assert_eq!(root.policy(), Ok(None));
    root.write("usr/share/selinux/strict/contexts/files/file_contexts", "");
    assert_eq!(
        root.policy(),
        Ok(Some(format!("{}/usr/share/selinux/strict", root.0)))
    );
    // The one in /etc comes first.
    root.write("etc/selinux/config", "# comment\nSELINUXTYPE=targeted\n");
    root.write("etc/selinux/targeted/contexts/files/file_contexts", "");
    assert_eq!(
        root.policy(),
        Ok(Some(format!("{}/etc/selinux/targeted", root.0)))
    );
}

/// The library reads the labels of files without SELinux in the kernel, too.
#[test]
fn labels_below_another_root() {
    if dlopen_libselinux(LOG_DEBUG).is_err() {
        println!("no libselinux, or not compiled in, skipping");
        return;
    }
    let root = Root::new();
    assert!(mac_label_context_new(Some(&root.0)).unwrap().is_none());
    assert!(mac_label_context_new(Some("/")).unwrap().is_none());
    assert!(mac_label_context_new(None).unwrap().is_none());

    root.write("etc/selinux/config", "SELINUXTYPE=targeted\n");
    root.write(
        "etc/selinux/targeted/contexts/files/file_contexts",
        "/.*\tsystem_u:object_r:default_t:s0\n\
         /etc(/.*)?\tsystem_u:object_r:etc_t:s0\n\
         /etc/shadow.*\t--\tsystem_u:object_r:shadow_t:s0\n\
         /etc/none(/.*)?\t<<none>>\n",
    );
    let context = mac_label_context_new(Some(&root.0)).unwrap().unwrap();
    let lib = dlopen_libselinux(LOG_DEBUG).unwrap();
    let lookup = |path: &str, mode| context.lookup(lib, path, mode);
    assert_eq!(
        lookup("/x", libc::S_IFREG).as_deref(),
        Ok("system_u:object_r:default_t:s0")
    );
    assert_eq!(
        lookup("/etc/shadow", libc::S_IFREG).as_deref(),
        Ok("system_u:object_r:shadow_t:s0")
    );
    assert_eq!(
        lookup("/etc/shadow", libc::S_IFDIR).as_deref(),
        Ok("system_u:object_r:etc_t:s0")
    );
    assert_eq!(lookup("/etc/none/x", libc::S_IFREG), Err(Errno::ENOENT));

    // Without SELinux the kernel knows no label for new files, and refuses to store one unless we are root.
    let dir = fs::File::open(&root.0).unwrap();
    if mac_selinux_use() || nix::unistd::geteuid().is_root() {
        println!("not on a system where labels can be set, skipping the rest");
        return;
    }
    assert_eq!(
        mkdirat_label(dir.as_fd(), "etc/new", 0o755, Some(&context)),
        Ok(())
    );
    let target = format!("{}/etc/link", root.0);
    let linked =
        symlinkat_atomic_full_label("x", AT_FDCWD, &target, SymlinkFlags::LABEL, Some(&context));
    assert_eq!(linked, Ok(()));
    assert_eq!(
        mkdirat_label(AT_FDCWD, "/proc/not-below-the-root", 0o755, Some(&context)),
        Err(Errno::EINVAL)
    );
    let fixed = label_fix_full(
        dir.as_fd(),
        Some("etc/new"),
        Some(&format!("{}/etc/new", root.0)),
        LabelFixFlags::empty(),
        Some(&context),
    );
    let label = getxattr_at_string(dir.as_fd(), "etc/new", "security.selinux", 0);
    assert_eq!((fixed, label.is_ok()), (Err(Errno::EPERM), false));
}

#[test]
fn sockets_are_bound_without_a_policy() {
    let dir = Root::new();
    let path = format!("{}/socket", dir.0);
    let a: SocketAddress = socket_address_parse_unix(&path).unwrap();
    let fd = socket(libc::AF_UNIX, libc::SOCK_STREAM, 0).unwrap();
    assert_eq!(mac_selinux_bind(fd.as_fd(), &a.sockaddr), Ok(()));
    assert!(fs::exists(path).unwrap());
}
