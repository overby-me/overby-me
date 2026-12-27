use super::*;
use sd_basic::tmpfile_util::mkdtemp_open;
use std::fs;

/// A root directory, removed when dropped.
struct Root(String);

impl Root {
    fn new() -> Self {
        Self(
            mkdtemp_open(Some("/tmp/test-discover-image-XXXXXX"), OFlag::empty())
                .unwrap()
                .1,
        )
    }

    fn dir(&self, p: &str) {
        fs::create_dir_all(format!("{}{p}", self.0)).unwrap();
    }

    fn file(&self, p: &str) {
        self.dir(p.rsplit_once('/').unwrap().0);
        fs::write(format!("{}{p}", self.0), "x").unwrap();
    }

    fn find(&self, class: ImageClass, name: &str) -> Result<Image> {
        image_find(Some(RuntimeScope::System), class, name, Some(&self.0))
    }

    fn discover(&self, class: ImageClass) -> Vec<(String, ImageType, String)> {
        let images = image_discover(Some(RuntimeScope::System), class, Some(&self.0)).unwrap();
        let mut l: Vec<_> = images
            .into_iter()
            .map(|(name, i)| {
                (
                    name,
                    i.image_type,
                    i.path.strip_prefix(&self.0).unwrap().to_owned(),
                )
            })
            .collect();
        l.sort();
        l
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = rm_rf(
            &self.0,
            RemoveFlags::ROOT | RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME,
        );
    }
}

fn entry(name: &str, image_type: ImageType, path: &str) -> (String, ImageType, String) {
    (name.into(), image_type, path.into())
}

/// From test-tables.c
#[test]
fn image_type_table() {
    for (t, s) in [
        (ImageType::Directory, "directory"),
        (ImageType::Subvolume, "subvolume"),
        (ImageType::Raw, "raw"),
        (ImageType::Block, "block"),
        (ImageType::Mstack, "mstack"),
    ] {
        assert_eq!(t.as_str(), s);
        assert_eq!(ImageType::from_string(s), Some(t));
    }
    assert_eq!(ImageType::from_string("xxx"), None);
}

#[test]
fn image_basename() {
    let t = |path, class, formats| {
        extract_image_basename(path, image_class_suffix_to_string(class), formats)
    };
    let ok = |a: &str, b: &str| Ok((a.to_owned(), b.to_owned()));
    let sysext = Some(ImageClass::Sysext);
    assert_eq!(
        t("/a/foo.raw", None, Some(&[".raw"][..])),
        ok("foo", ".raw")
    );
    assert_eq!(
        t("/a/foo.sysext.raw", sysext, Some(&[".raw"][..])),
        ok("foo", ".sysext.raw")
    );
    assert_eq!(
        t("/a/foo.sysext.raw", None, Some(&[".raw"][..])),
        ok("foo.sysext", ".raw")
    );
    assert_eq!(
        t("/a/foo.confext.raw", sysext, Some(&[".raw"][..])),
        ok("foo.confext", ".raw")
    );
    assert_eq!(t("/a/foo", None, Some(&[".raw"][..])), Err(Errno::EINVAL));
    assert_eq!(
        t("/a/foo", None, Some(&[".raw", ".mstack", ""][..])),
        ok("foo", "")
    );
    assert_eq!(t("/a/foo.raw", None, None), ok("foo.raw", ""));
    assert_eq!(t("/a/.raw", None, Some(&[".raw"][..])), Err(Errno::EINVAL));
    assert_eq!(t("/", None, None), Err(Errno::EADDRNOTAVAIL));
}

#[test]
fn find_and_discover() {
    use ImageClass::*;
    let r = Root::new();
    r.dir("/var/lib/machines/tree");
    r.file("/var/lib/machines/disk.raw");
    r.file("/var/lib/machines/README");
    r.file("/var/lib/machines/.sysupdate.tmp.raw");
    r.file("/run/machines/disk.raw");
    r.dir("/etc/machines");
    std::os::unix::fs::symlink(
        "/var/lib/machines/tree",
        format!("{}/etc/machines/link", r.0),
    )
    .unwrap();
    std::os::unix::fs::symlink("/nowhere", format!("{}/etc/machines/dangling", r.0)).unwrap();
    r.dir("/var/lib/machines/.hidden");

    let d = r.discover(Machine);
    let tree = if d.iter().any(|(_, t, _)| *t == ImageType::Subvolume) {
        ImageType::Subvolume
    } else {
        ImageType::Directory
    };
    assert_eq!(
        d,
        [
            entry(".hidden", ImageType::Directory, "/var/lib/machines/.hidden"),
            entry(".host", tree, ""),
            entry("disk", ImageType::Raw, "/run/machines/disk.raw"),
            entry("link", ImageType::Directory, "/var/lib/machines/tree"),
            entry("tree", ImageType::Directory, "/var/lib/machines/tree"),
        ]
    );
    let disk = r.find(Machine, "disk").unwrap();
    assert_eq!(
        (
            disk.class,
            disk.name.as_str(),
            disk.limit,
            disk.discoverable
        ),
        (Some(Machine), "disk", 1, true)
    );
    assert!(!image_is_read_only(&disk) && disk.mtime != 0 && disk.inode != 0);
    assert!(image_is_read_only(&r.find(Machine, ".hidden").unwrap()));
    assert!(image_is_host(&r.find(Machine, ".host").unwrap()));
    for name in ["dangling", "README", "nope", "a/b", ""] {
        assert_eq!(r.find(Machine, name).err(), Some(Errno::ENOENT), "{name}");
    }
    assert_eq!(r.find(Portable, "disk").err(), Some(Errno::ENOENT));
    let exists = |name| image_exists(Some(RuntimeScope::System), Machine, name, Some(&r.0));
    assert_eq!((exists("link"), exists("nope")), (Ok(true), Ok(false)));

    let json = image_to_json(&disk);
    assert_eq!(json["Type"], "raw");
    assert_eq!(json["Class"], "machine");
    assert_eq!(json["Limit"], 1);
    assert_eq!(json["ReadOnly"], false);
}

#[test]
fn class_suffixes() {
    use ImageClass::*;
    let r = Root::new();
    r.file("/var/lib/extensions/a.sysext.raw");
    r.file("/var/lib/extensions/b.raw");
    r.dir("/var/lib/extensions/c.sysext");
    r.file("/.extra/sysext/d.sysext.raw");
    let d = |l: &[(String, ImageType, String)]| l.iter().map(|e| e.0.clone()).collect::<Vec<_>>();
    assert_eq!(d(&r.discover(Sysext)), ["a", "b", "c"]);
    assert!(r.find(Sysext, "a").unwrap().path.ends_with("/a.sysext.raw"));
    r.file("/etc/initrd-release");
    assert_eq!(d(&r.discover(Sysext)), ["a", "b", "c", "d"]);
}

#[test]
fn versioned() {
    use ImageClass::*;
    let r = Root::new();
    r.file("/var/lib/portables/app.raw.v/app_1.0.raw");
    r.file("/var/lib/portables/app.raw.v/app_1.1.raw");
    r.file("/var/lib/portables/app.raw.v/app_1.2+0-3.raw");
    r.dir("/var/lib/portables/tree.v/tree_7");
    r.dir("/var/lib/portables/empty.v");
    r.dir("/var/lib/extensions/ext.sysext.v/ext_3.sysext");
    assert_eq!(
        r.discover(Portable),
        [
            entry(
                "app",
                ImageType::Raw,
                "/var/lib/portables/app.raw.v/app_1.1.raw"
            ),
            entry(
                "tree",
                ImageType::Directory,
                "/var/lib/portables/tree.v/tree_7"
            ),
        ]
    );
    assert!(
        r.find(Portable, "app")
            .unwrap()
            .path
            .ends_with("/app_1.1.raw")
    );
    assert!(r.find(Portable, "tree").unwrap().path.ends_with("/tree_7"));
    assert_eq!(r.find(Portable, "empty").err(), Some(Errno::ENOENT));
    assert_eq!(r.find(Portable, "tree.v").err(), Some(Errno::ENOENT));
    assert!(
        r.find(Sysext, "ext")
            .unwrap()
            .path
            .ends_with("/ext.sysext.v/ext_3.sysext")
    );
}

#[test]
fn from_path() {
    let r = Root::new();
    r.file("/somewhere/foo.raw");
    r.file("/somewhere/foo.txt");
    let i = image_from_path(&format!("{}/somewhere/foo.raw", r.0)).unwrap();
    assert_eq!(
        (i.class, i.name.as_str(), i.image_type, i.discoverable),
        (None, "foo", ImageType::Raw, false)
    );
    assert_eq!(
        image_from_path(&format!("{}/somewhere/foo.txt", r.0)).err(),
        Some(Errno::EMEDIUMTYPE)
    );
    assert_eq!(
        image_from_path(&format!("{}/nowhere", r.0)).err(),
        Some(Errno::ENOENT)
    );
    let host = image_from_path("/").unwrap();
    assert_eq!((host.name.as_str(), host.path.as_str()), (".host", "/"));
    assert_eq!(image_remove(&host, RuntimeScope::System), Err(Errno::EROFS));
}

#[test]
fn metadata_of_a_directory() {
    let r = Root::new();
    r.dir("/var/lib/portables/app/etc");
    r.dir("/var/lib/portables/app/usr/lib");
    let p = |f: &str| format!("{}/var/lib/portables/app{f}", r.0);
    fs::write(p("/usr/lib/os-release"), "ID=foo\nVERSION_ID=7\n").unwrap();
    fs::write(p("/etc/hostname"), "# comment\nfuzz\n").unwrap();
    fs::write(p("/etc/machine-info"), "DEPLOYMENT=prod\n").unwrap();
    fs::write(p("/etc/machine-id"), "0123456789abcdef0123456789abcdef\n").unwrap();
    let mut i = r.find(ImageClass::Portable, "app").unwrap();
    // Without the global lock, for which one has to be root.
    read_directory_metadata(&mut i).unwrap();
    assert_eq!(i.hostname.as_deref(), Some("fuzz"));
    assert_eq!(i.os_release, ["ID", "foo", "VERSION_ID", "7"]);
    assert_eq!(i.machine_info, ["DEPLOYMENT", "prod"]);
    assert_eq!(i.machine_id.to_string(), "0123456789abcdef0123456789abcdef");
    assert!(i.sysext_release.is_empty());
}

#[test]
fn locks() {
    let r = Root::new();
    r.file("/a.raw");
    let p = format!("{}/a.raw", r.0);
    let exclusive = libc::LOCK_EX | libc::LOCK_NB;
    let scope = RuntimeScope::System;
    assert_eq!(
        image_path_lock(scope, "a.raw", exclusive, false).err(),
        Some(Errno::EINVAL)
    );
    assert_eq!(
        image_path_lock(scope, &p, 0, false).err(),
        Some(Errno::EINVAL)
    );
    assert_eq!(
        image_path_lock(scope, "/", exclusive, false).err(),
        Some(Errno::EBUSY)
    );
    assert!(
        image_path_lock(scope, "/", libc::LOCK_SH, false)
            .unwrap()
            .local
            .is_none()
    );
    let l = image_path_lock(scope, &p, exclusive, false).unwrap();
    assert!(l.local.is_some() && l.global.is_none());
    assert!(fs::exists(format!("{}/.#a.raw.lck", r.0)).unwrap());
    drop(l);
    assert!(!fs::exists(format!("{}/.#a.raw.lck", r.0)).unwrap());
    assert_eq!(
        image_name_lock(scope, ".host", exclusive).err(),
        Some(Errno::EBUSY)
    );
    assert_eq!(
        image_name_lock(scope, "a/b", exclusive).err(),
        Some(Errno::EINVAL)
    );
}

/// Runs the test once more, with directories of its own for a user, and there the closure.
fn as_user<F: FnOnce(&Root)>(f: F) {
    const MARKER: &str = "TEST_DISCOVER_IMAGE_USER";
    if let Ok(p) = std::env::var(MARKER) {
        return f(&std::mem::ManuallyDrop::new(Root(p)));
    }
    let r = Root::new();
    r.dir("/run");
    r.dir("/state/machines");
    r.dir("/config");
    let (path, _) = std::any::type_name::<F>()
        .split_once("::{{closure}}")
        .unwrap();
    let (_, test) = path.split_once("::").unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(MARKER, &r.0)
        .env("XDG_RUNTIME_DIR", format!("{}/run", r.0))
        .env("XDG_STATE_HOME", format!("{}/state", r.0))
        .env("XDG_CONFIG_HOME", format!("{}/config", r.0))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn operations() {
    as_user(|r| {
        let scope = RuntimeScope::User;
        let p = |rest: &str| format!("{}/state/machines{rest}", r.0);
        let there = |rest: &str| fs::exists(p(rest)).unwrap();
        let find = |name| image_find(Some(scope), ImageClass::Machine, name, None);
        r.file("/state/machines/disk.raw");
        r.file("/state/machines/disk.nspawn");
        r.file("/state/machines/disk.roothash");
        r.file("/config/systemd/nspawn/disk.nspawn");
        r.file("/state/machines/tree/etc/hostname");

        assert_eq!(image_get_pool_path(scope, ImageClass::Machine), Ok(p("")));
        assert_eq!(
            image_root_pick(scope, ImageClass::Portable, false),
            Ok(p(""))
        );

        // Names that are not free, or not valid.
        let mut disk = find("disk").unwrap();
        assert_eq!(image_rename(&mut disk, "tree", scope), Err(Errno::EEXIST));
        assert_eq!(image_rename(&mut disk, "a/b", scope), Err(Errno::EINVAL));
        assert_eq!(image_clone(&disk, "tree", false, scope), Err(Errno::EEXIST));

        image_rename(&mut disk, "new", scope).unwrap();
        assert_eq!((disk.name.as_str(), &disk.path), ("new", &p("/new.raw")));
        assert!(there("/new.raw") && there("/new.nspawn") && there("/new.roothash"));
        assert!(!there("/disk.raw") && !there("/disk.nspawn") && !there("/disk.roothash"));
        assert!(fs::exists(format!("{}/config/systemd/nspawn/new.nspawn", r.0)).unwrap());

        // Somebody else has it.
        let lock = image_path_lock(scope, &disk.path, libc::LOCK_SH, true).unwrap();
        assert!(lock.global.is_some() && lock.local.is_some());
        assert!(matches!(
            image_remove(&disk, scope),
            Err(Errno::EAGAIN | Errno::EBUSY)
        ));
        drop(lock);

        image_clone(&disk, "copy", true, scope).unwrap();
        assert!(there("/copy.raw") && there("/copy.nspawn") && there("/copy.roothash"));
        let mut copy = find("copy").unwrap();
        assert!(copy.read_only);
        image_read_only(&mut copy, false, scope).unwrap();
        assert!(!copy.read_only && !find("copy").unwrap().read_only);
        image_remove(&copy, scope).unwrap();
        assert!(!there("/copy.raw") && !there("/copy.nspawn") && there("/new.raw"));

        let tree = find("tree").unwrap();
        image_clone(&tree, "tree2", false, scope).unwrap();
        assert_eq!(fs::read(p("/tree2/etc/hostname")).unwrap(), b"x");
        // Only root may remove a subvolume, which is what the clone is on btrfs.
        match (
            find("tree2").unwrap().image_type,
            image_remove(&find("tree2").unwrap(), scope),
        ) {
            (ImageType::Subvolume, Err(Errno::EPERM)) => {}
            (_, r) => {
                r.unwrap();
                assert!(!there("/tree2") && there("/tree/etc/hostname"));
                assert_eq!(find("tree2").err(), Some(Errno::ENOENT));
            }
        }

        let mut tree = tree;
        image_read_metadata(&mut tree, None, None, scope).unwrap();
        assert!(tree.metadata_valid);
        assert_eq!(tree.hostname.as_deref(), Some("x"));
    });
}
