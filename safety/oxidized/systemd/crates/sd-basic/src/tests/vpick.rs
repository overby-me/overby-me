use super::*;
use crate::rm_rf::{RemoveFlags, rm_rf};
use crate::tmpfile_util::mkdtemp_malloc;
use std::os::unix::fs::symlink;

struct TempDir(String);

impl TempDir {
    fn new(sub: &str, files: &[&str], dirs: &[&str]) -> Self {
        let p = mkdtemp_malloc(None).unwrap();
        std::fs::create_dir(path_join(&[&p, sub])).unwrap();
        for f in files {
            std::fs::write(path_join(&[&p, sub, f]), f).unwrap();
        }
        for d in dirs {
            std::fs::create_dir(path_join(&[&p, sub, d])).unwrap();
        }
        Self(p)
    }

    fn join(&self, name: &str) -> String {
        path_join(&[&self.0, name])
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = rm_rf(&self.0, RemoveFlags::ROOT | RemoveFlags::PHYSICAL);
    }
}

fn pick(path: &str, filters: &[PickFilter], flags: PickFlags) -> Option<PickResult> {
    path_pick(None, AT_FDCWD, AT_FDCWD, path, filters, flags).unwrap()
}

/// Version, architecture and file name.
fn found(r: Option<PickResult>) -> (Option<String>, Option<Architecture>, String) {
    let r = r.unwrap();
    assert_eq!(r.st.st_mode & libc::S_IFMT, libc::S_IFREG);
    (
        r.version,
        r.architecture,
        r.path.rsplit('/').next().unwrap().into(),
    )
}

fn is(
    version: &str,
    architecture: Option<Architecture>,
    name: &str,
) -> (Option<String>, Option<Architecture>, String) {
    (Some(version.into()), architecture, name.into())
}

const BOTH: PickFlags = PickFlags::ARCHITECTURE.union(PickFlags::TRIES);

#[test]
fn test_path_pick() {
    use Architecture as A;
    let t = TempDir::new(
        "foo.v",
        &[
            "foo_5.5.raw",
            "foo_55.raw",
            "foo_5.raw",
            "foo_5_ia64.raw",
            "foo_7.raw",
            "foo_7_x86-64.raw",
            "foo_55_x86-64.raw",
            "foo_55_x86.raw",
            "foo_99_x86.raw",
            "foo_100_sparc.raw",
            "quux_1_s390.raw",
            "quux_2_s390+4-6.raw",
            "quux_3_s390+0-10.raw",
        ],
        &[],
    );
    let pp = t.join("foo.v");
    let x86 = matches!(native_architecture(), A::X86 | A::X86_64);

    let mut filter = PickFilter {
        suffix: Some(".raw"),
        ..Default::default()
    };
    if x86 {
        assert_eq!(
            found(pick(&pp, &[filter], BOTH)),
            is("99", Some(A::X86), "foo_99_x86.raw")
        );
    }
    filter.architecture = Some(A::X86_64);
    assert_eq!(
        found(pick(&pp, &[filter], BOTH)),
        is("55", Some(A::X86_64), "foo_55_x86-64.raw")
    );
    filter.architecture = Some(A::Ia64);
    assert_eq!(
        found(pick(&pp, &[filter], BOTH)),
        is("5", Some(A::Ia64), "foo_5_ia64.raw")
    );

    filter.architecture = None;
    filter.version = Some("5");
    assert_eq!(
        found(pick(&pp, &[filter], BOTH)),
        is("5", None, "foo_5.raw")
    );
    filter.architecture = Some(A::Ia64);
    assert_eq!(
        found(pick(&pp, &[filter], BOTH)),
        is("5", Some(A::Ia64), "foo_5_ia64.raw")
    );
    // Specific enough to do without searching the directory.
    assert_eq!(
        found(pick(&pp, &[filter], PickFlags::ARCHITECTURE)),
        is("5", Some(A::Ia64), "foo_5_ia64.raw")
    );
    filter.architecture = Some(A::Cris);
    assert!(pick(&pp, &[filter], BOTH).is_none());

    std::fs::remove_file(t.join("foo.v/foo_99_x86.raw")).unwrap();
    filter.architecture = None;
    filter.version = None;
    if native_architecture() == A::X86_64 {
        assert_eq!(
            found(pick(&pp, &[filter], BOTH)),
            is("55", Some(A::X86_64), "foo_55_x86-64.raw")
        );
        let pattern = t.join("foo.v/foo___.raw");
        assert_eq!(
            found(pick(&pattern, &[filter], BOTH)),
            is("55", Some(A::X86_64), "foo_55_x86-64.raw")
        );
    }

    let literal = t.join("foo.v/foo_5.raw");
    filter.type_mask = 1 << libc::DT_DIR;
    assert!(pick(&literal, &[filter], BOTH).is_none());
    filter.type_mask = 1 << libc::DT_REG;
    let r = pick(&literal, &[filter], BOTH).unwrap();
    assert_eq!((r.version, r.architecture, r.path), (None, None, literal));

    filter.architecture = Some(A::S390);
    filter.basename = Some("quux");
    let r = pick(&pp, &[filter], BOTH).unwrap();
    assert_eq!((r.tries_left, r.tries_done), (4, 6));
    assert_eq!(
        found(Some(r)),
        is("2", Some(A::S390), "quux_2_s390+4-6.raw")
    );
}

#[test]
fn test_path_uses_vpick() {
    for path in [
        "foo.v",
        "path/to/foo.v",
        "./path/to/foo.v",
        "path/to.v/foo.v",
        "path/to/foo.raw.v",
        "/var/lib/machines/mymachine.raw.v/",
        "path/to.v/foo___.hi/a.v",
        "to.v/foo___.raw",
        "path/to.v/foo___.raw",
    ] {
        assert_eq!(path_uses_vpick(path), Ok(true), "{path}");
    }
    for path in [
        "path/to/foo.mp4.vtt",
        "path/to/foo.mp4.v.1",
        "path/to.v/a",
        "path/to/foo___.raw",
        "path/to.v/foo__",
        "foo___.raw",
        "/",
        ".",
    ] {
        assert_eq!(path_uses_vpick(path), Ok(false), "{path}");
    }
    assert_eq!(path_uses_vpick(""), Err(Errno::EINVAL));
}

#[test]
fn pick_filter_image_any() {
    let files = [
        "test_1.raw",
        "test_2.raw",
        "test_3.raw",
        "test_10.txt",
        "test_11.img",
        "test_12",
    ];
    let t = TempDir::new("test.v", &files, &["test_4", "test_5"]);
    let pp = t.join("test.v");
    let a = PickFlags::ARCHITECTURE;

    let r = pick(&pp, &PICK_FILTER_IMAGE_ANY, a).unwrap();
    assert!(r.version.as_deref() == Some("5") && r.path.ends_with("/test_5"));
    assert!(
        pick(&pp, &[PICK_FILTER_IMAGE_DIR], a)
            .unwrap()
            .path
            .ends_with("/test_5")
    );

    for d in ["test_4", "test_5"] {
        std::fs::remove_dir(path_join(&[&pp, d])).unwrap();
    }
    assert_eq!(
        found(pick(&pp, &PICK_FILTER_IMAGE_ANY, a)),
        is("3", None, "test_3.raw")
    );
    assert_eq!(
        found(pick(&pp, &[PICK_FILTER_IMAGE_RAW], a)),
        is("3", None, "test_3.raw")
    );
    for f in ["test_1.raw", "test_2.raw", "test_3.raw"] {
        std::fs::remove_file(path_join(&[&pp, f])).unwrap();
    }
    assert!(pick(&pp, &PICK_FILTER_IMAGE_ANY, a).is_none());
}

#[test]
fn path_pick_resolve() {
    let t = TempDir::new("resolve.v", &[], &[]);
    std::fs::write(t.join("target_file.raw"), "target").unwrap();
    std::fs::create_dir(t.join("target_dir")).unwrap();
    symlink("../target_file.raw", t.join("resolve.v/resolve_2.raw")).unwrap();
    symlink("../target_dir", t.join("resolve.v/resolve_1")).unwrap();
    symlink("target_file.raw", t.join("intermediate_link.raw")).unwrap();
    symlink(
        "../intermediate_link.raw",
        t.join("resolve.v/resolve_3.raw"),
    )
    .unwrap();

    let pp = t.join("resolve.v");
    let name = |filter, flags| {
        pick(&pp, &[filter], PickFlags::ARCHITECTURE | flags)
            .unwrap()
            .path
    };
    for (filter, entry, target) in [
        (PICK_FILTER_IMAGE_RAW, "/resolve_3.raw", "/target_file.raw"),
        (PICK_FILTER_IMAGE_DIR, "/resolve_1", "/target_dir"),
    ] {
        assert!(name(filter, PickFlags::empty()).ends_with(entry));
        assert!(name(filter, PickFlags::RESOLVE).ends_with(target));
    }
}

#[test]
fn test_pick_result_compare() {
    let result = |path: &str| {
        let fd =
            nix::fcntl::open("/dev/null", OFlag::O_PATH, nix::sys::stat::Mode::empty()).unwrap();
        let st = fstat(&fd).unwrap();
        PickResult {
            path: path.into(),
            fd,
            st,
            version: None,
            architecture: None,
            tries_left: u32::MAX,
            tries_done: u32::MAX,
        }
    };
    let (mut a, mut b) = (result("/a"), result("/b"));
    let none = PickFlags::empty();
    let less = |a: &PickResult, b: &PickResult, flags| {
        assert!(
            pick_result_compare(a, b, flags).is_lt() && pick_result_compare(b, a, flags).is_gt()
        );
    };
    less(&a, &b, none);
    assert!(pick_result_compare(&a, &a, none).is_eq());

    (a.version, b.version) = (Some("1".into()), Some("2".into()));
    less(&a, &b, none);
    (a.version, b.version) = (None, None);

    (a.tries_left, b.tries_left) = (0, 1);
    less(&a, &b, PickFlags::TRIES);
    (a.tries_left, b.tries_left) = (1, 5);
    less(&a, &b, PickFlags::TRIES);
    (a.tries_left, b.tries_left, a.tries_done, b.tries_done) = (3, 3, 5, 1);
    less(&a, &b, PickFlags::TRIES);
    (a.tries_left, b.tries_left, a.tries_done, b.tries_done) =
        (u32::MAX, u32::MAX, u32::MAX, u32::MAX);

    (a.architecture, b.architecture) = (Some(native_architecture()), Some(Architecture::Alpha));
    less(&a, &b, none);
    less(&b, &a, PickFlags::ARCHITECTURE);
    (a.version, b.version) = (Some("1".into()), Some("2".into()));
    less(&a, &b, PickFlags::ARCHITECTURE);
}
