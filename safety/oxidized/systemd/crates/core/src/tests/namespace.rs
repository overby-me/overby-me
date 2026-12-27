use super::*;
use sd_basic::virt::{Virtualization, detect_container};

#[test]
fn bpf_delegate_names() {
    assert_eq!(
        bpf_delegate_commands_from_string("BPFMapCreate,BPFProgLoad"),
        Ok(1 << 0 | 1 << 5)
    );
    assert_eq!(
        bpf_delegate_commands_to_string(1 << 0 | 1 << 5),
        "BPFMapCreate,BPFProgLoad"
    );
    assert_eq!(bpf_delegate_maps_from_string("any"), Ok(u64::MAX));
    assert_eq!(bpf_delegate_maps_to_string(u64::MAX), "any");
    assert_eq!(
        bpf_delegate_programs_from_string("BPFNoSuchThing,BPFProgTypeXdp"),
        Ok(1 << 6)
    );
    assert_eq!(bpf_delegate_programs_to_string(0), "");
    assert_eq!(
        bpf_delegate_attachments_to_string(1 << 63 | 1),
        "BPFCgroupInetIngress,63"
    );
}

#[test]
fn shareable_namespace_path_has_to_be_of_the_right_type() {
    let (a, b) =
        sd_basic::socket_util::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0)
            .unwrap();
    let s = [a, b];
    assert_eq!(
        open_shareable_ns_path(&s, "/proc/self/ns/net", libc::CLONE_NEWIPC),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        open_shareable_ns_path(&s, "/proc/self/ns/net", libc::CLONE_NEWNET),
        Ok(true)
    );
    assert_eq!(
        open_shareable_ns_path(&s, "/proc/self/ns/net", libc::CLONE_NEWNET),
        Ok(false)
    );
}

fn paths(l: &[&str]) -> Vec<String> {
    l.iter().map(|s| (*s).into()).collect()
}

/// The mounts for these settings in the order they would be made, as `path mode`.
fn mounts(p: &NamespaceParameters, root: &str) -> Vec<String> {
    let mut ml = collect_mounts(p, root, true).unwrap();
    prefix_where_needed(&mut ml, root);
    sort_and_drop_unused_mounts(&mut ml, root);
    ml.iter()
        .map(|m| {
            let ignore = if m.ignore { "-" } else { "" };
            let path = m.path.strip_prefix(root).unwrap_or(&m.path);
            format!(
                "{ignore}{path} {}{}",
                m.mode,
                if m.is_read_only() { " ro" } else { "" }
            )
        })
        .collect()
}

#[test]
fn mounts_are_ordered_and_redundant_ones_dropped() {
    let (rw, ro) = (
        paths(&["/var", "-/var/lib", "/usr/local"]),
        paths(&["/usr", "/etc/ssl"]),
    );
    let inaccessible = paths(&["-/usr/local/secret"]);
    let p = NamespaceParameters {
        read_write_paths: &rw,
        read_only_paths: &ro,
        inaccessible_paths: &inaccessible,
        protect_system: ProtectSystem::Strict,
        protect_home: ProtectHome::Yes,
        ..NamespaceParameters::new(RuntimeScope::System)
    };
    assert_eq!(
        mounts(&p, "/root-dir"),
        [
            // /usr and /etc/ssl are read-only already, and /var/lib is writable.
            "/ read-only ro",
            "/dev read-write-implicit",
            "-/home inaccessible ro",
            "/proc read-write-implicit",
            "-/root inaccessible ro",
            "-/run/credentials inaccessible ro",
            "-/run/user inaccessible ro",
            "/sys read-write-implicit",
            "/usr/local read-write",
            "-/usr/local/secret inaccessible ro",
            "/var read-write",
        ]
    );
}

#[test]
fn explicit_settings_override_the_fallbacks() {
    let tmpfs = [TemporaryFileSystem {
        path: "/run".into(),
        options: Some("ro,size=1m".into()),
    }];
    let binds = [
        BindMount {
            source: "/a".into(),
            destination: "/opt/x/".into(),
            ..Default::default()
        },
        BindMount {
            source: "/b".into(),
            destination: "/opt/x".into(),
            read_only: true,
            ..Default::default()
        },
    ];
    let p = NamespaceParameters {
        bind_mounts: &binds,
        temporary_filesystems: &tmpfs,
        private_dev: true,
        private_network: true,
        mount_apivfs: true,
        private_tmp: PrivateTmp::Disconnected,
        private_var_tmp: PrivateTmp::Disconnected,
        private_namespace_dir: Some("/run/systemd"),
        creds_path: Some("/run/credentials/a.service"),
        ..NamespaceParameters::new(RuntimeScope::System)
    };
    let ml = mounts(&p, "/root-dir");
    assert_eq!(
        ml,
        [
            "/run/systemd/unit-private-tmp private-tmpfs",
            "/dev private-dev",
            "/opt/x/ bind ro",
            "/proc procfs",
            "/run tmpfs ro",
            "/run/credentials tmpfs ro",
            "/run/credentials/a.service bind ro",
            "/sys private-sysfs",
            "/tmp/ bind",
            "/var/tmp/ bind",
        ]
    );
}

#[test]
fn what_is_below_an_inaccessible_path_is_dropped() {
    let inaccessible = paths(&["/srv"]);
    let (rw, exec) = (paths(&["/srv/a", "+/data"]), paths(&["/srv/a/b", "/data"]));
    let p = NamespaceParameters {
        inaccessible_paths: &inaccessible,
        read_write_paths: &rw,
        exec_paths: &exec,
        ..NamespaceParameters::new(RuntimeScope::System)
    };
    let mut ml = collect_mounts(&p, "/r", true).unwrap();
    prefix_where_needed(&mut ml, "/r");
    sort_and_drop_unused_mounts(&mut ml, "/r");
    assert_eq!(
        ml.iter().map(|m| m.path.as_str()).collect::<Vec<_>>(),
        ["/r/data", "/r/run/credentials", "/r/srv"]
    );
    // The flags of the entry that was dropped are kept.
    assert!(ml[0].mode == MountMode::ReadWrite && ml[0].is_exec());
    assert_eq!(ml[0].unprefixed_path(), "/data");
}

#[test]
fn duplicate_extensions_and_mounts_outside_of_the_root() {
    let image = |path: &str, hash: &[u8]| MountEntry {
        has_prefix: true,
        source: Some(path.into()),
        verity: VeritySettings {
            root_hash: hash.into(),
            ..Default::default()
        },
        ..MountEntry::new(path, MountMode::ExtensionImage)
    };
    let mut ml = vec![
        MountEntry::new("/elsewhere", MountMode::ReadOnly),
        MountEntry::new("/r/usr", MountMode::Overlay),
        image("/x/2", &[1]),
        image("/x/1", &[2]),
        image("/x/0", &[1]),
        image("/x/3", &[]),
        image("/x/4", &[]),
    ];
    sort_and_drop_unused_mounts(&mut ml, "/r");
    let left: Vec<_> = ml.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(left, ["/x/1", "/x/2", "/x/3", "/x/4", "/r/usr"]);
}

#[test]
fn extensions_become_overlays() {
    let dir = mkdtemp_malloc(None).unwrap();
    std::fs::create_dir(path_join(&[&dir, "a"])).unwrap();
    std::fs::write(path_join(&[&dir, "b.raw"]), "").unwrap();
    let images =
        [("b.raw", false), ("missing.raw", true)].map(|(name, ignore_enoent)| MountImage {
            source: path_join(&[&dir, name]),
            destination: None,
            mount_options: None,
            ignore_enoent,
            kind: MountImageType::Extension,
        });
    let directories = [path_join(&[&dir, "a"]), format!("-{dir}/missing")];
    let hierarchies = paths(&["/usr", "/opt"]);
    let mut ml = MountList::new();
    append_extensions(
        &mut ml,
        "/r",
        Some("/n"),
        &hierarchies,
        &images[1..],
        &directories[1..],
    )
    .unwrap();
    assert_eq!(
        ml.iter()
            .map(|m| m.overlay_layers.len())
            .collect::<Vec<_>>(),
        [0, 0]
    );
    ml.clear();

    let r = append_extensions(
        &mut ml,
        "/r",
        Some("/n"),
        &hierarchies,
        &images,
        &directories,
    );
    std::fs::remove_dir_all(&dir).unwrap();
    r.unwrap();
    let l: Vec<_> = ml
        .iter()
        .map(|m| (m.path.as_str(), m.mode, m.overlay_layers.clone()))
        .collect();
    assert_eq!(
        l,
        [
            ("/n/unit-extensions/0", MountMode::ExtensionImage, vec![]),
            // The image that is missing keeps its number.
            (
                "/n/unit-extensions/2",
                MountMode::ExtensionDirectory,
                vec![]
            ),
            (
                "/r/usr",
                MountMode::Overlay,
                paths(&["/n/unit-extensions/0/usr", "/n/unit-extensions/2/usr"])
            ),
            (
                "/r/opt",
                MountMode::Overlay,
                paths(&["/n/unit-extensions/0/opt", "/n/unit-extensions/2/opt"])
            ),
        ]
    );
}

#[test]
fn read_only_namespaces() {
    let (root, rw) = (paths(&["/"]), paths(&["/var"]));
    let mut p = NamespaceParameters {
        read_only_paths: &root,
        ..NamespaceParameters::new(RuntimeScope::System)
    };
    assert!(!namespace_read_only(&p));
    p.protect_home = ProtectHome::Tmpfs;
    assert!(namespace_read_only(&p));
    p.read_write_paths = &rw;
    assert!(!namespace_read_only(&p));
}

#[test]
fn test_namespace_cleanup_tmpdir() {
    namespace_cleanup_tmpdir(RUN_SYSTEMD_EMPTY);
    let dir = mkdtemp_malloc(Some("/tmp/systemd-test-namespace.XXXXXX")).unwrap();
    std::fs::create_dir(path_join(&[&dir, "tmp"])).unwrap();
    namespace_cleanup_tmpdir(&dir);
    assert!(!std::fs::exists(&dir).unwrap());
}

#[test]
fn tmpdir() {
    use std::os::unix::fs::MetadataExt;

    // In a process of its own, since the umask is shared with the other tests, some of which change it.
    const ALONE: &str = "NAMESPACE_TEST_ALONE";
    if std::env::var_os(ALONE).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "namespace::tests::tmpdir", "--nocapture"])
            .env(ALONE, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let boot_id = sd_id128_get_boot().unwrap();
    let device =
        "sys-devices-pci0000:00-0000:00:1a.0-usb3-3\\x2d1-3\\x2d1:1.0-bluetooth-hci0.device";
    for id in ["abcd.service", device] {
        for prefix in ["/tmp", "/var/tmp"] {
            let d = setup_tmp_dir_one(id, prefix).unwrap();
            if d == RUN_SYSTEMD_EMPTY {
                continue;
            }
            assert!(d.starts_with(&format!("{prefix}/systemd-private-{boot_id}-{id}-")));
            let mode = |p: &str| std::fs::metadata(p).unwrap().mode();
            assert_eq!(mode(&d), libc::S_IFDIR | 0o700);
            assert_eq!(mode(&path_join(&[&d, "tmp"])), libc::S_IFDIR | 0o1777);
            namespace_cleanup_tmpdir(&d);
            assert!(!std::fs::exists(&d).unwrap());
        }
    }
}

/// Runs `f` as root in a child, or not at all. The status is what `f` returns.
fn as_root(name: &str, f: impl FnOnce() -> i32) -> Option<PidRef> {
    if !geteuid().is_root() {
        return None;
    }
    match pidref_safe_fork(name, ForkFlags::LOG | ForkFlags::DEATHSIG_SIGKILL).unwrap() {
        ForkResult::Parent(pidref) => Some(pidref),
        ForkResult::Child(_) => {
            let status = f();
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe { libc::_exit(status) }
        }
    }
}

#[test]
fn only_the_first_one_creates_a_shareable_namespace() {
    const NOPERM: i32 = 77;
    for nsflag in [libc::CLONE_NEWNET, libc::CLONE_NEWIPC] {
        let (a, b) = socketpair(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0).unwrap();
        let s = [a, b];
        let children: Vec<_> = (0..3)
            .filter_map(|_| {
                as_root("(share-ns)", || match setup_shareable_ns(&s, nsflag) {
                    Ok(created) => created.into(),
                    Err(e) if errno_is_privilege(e) => NOPERM,
                    Err(_) => 78,
                })
            })
            .collect();
        let wait = |c| pidref_wait_for_terminate_and_check(None, c, WaitFlags::LOG).unwrap();
        let status: Vec<_> = children.iter().map(wait).collect();
        if !status.is_empty() && !status.contains(&NOPERM) {
            assert_eq!(status.iter().sum::<i32>(), 1);
        }
    }
}

#[test]
fn protect_kernel_logs() {
    if !std::fs::exists("/dev/kmsg").unwrap()
        || detect_container().is_ok_and(|v| v != Virtualization::None)
    {
        return;
    }
    let child = as_root("(protect)", || {
        let mut p = NamespaceParameters {
            protect_kernel_logs: true,
            ..NamespaceParameters::new(RuntimeScope::System)
        };
        if File::open("/dev/kmsg").is_err() || setup_namespace(&mut p).is_err() {
            return 1;
        }
        // SAFETY: takes no pointers.
        unsafe { libc::setresuid(UID_NOBODY, UID_NOBODY, UID_NOBODY) };
        let r = File::open("/dev/kmsg").map_err(|e| errno_of(&e));
        if r.err() == Some(Errno::EACCES) { 0 } else { 2 }
    });
    if let Some(child) = child {
        assert_eq!(
            pidref_wait_for_terminate_and_check(None, &child, WaitFlags::LOG),
            Ok(0)
        );
    }
}
