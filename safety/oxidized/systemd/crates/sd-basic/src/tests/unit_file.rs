use super::*;
use crate::initrd_util::in_initrd_force;
use crate::log::LOG_INFO;
use crate::path_lookup::{LookupPathsFlags, lookup_paths_init};
use crate::runtime_scope::RuntimeScope;
use crate::strv::strv_new;

#[test]
fn aliases_have_to_match_in_type_and_instance() {
    for (src, dst, expected) in [
        ("/path/a.service", "/other/b.service", Ok(())),
        ("/path/a.service", "/other/b.socket", Err(Errno::EXDEV)),
        ("/path/a.service", "/other/b.foobar", Err(Errno::EXDEV)),
        ("/path/a@.service", "/other/b@.service", Ok(())),
        ("/path/a@.service", "/other/b@.socket", Err(Errno::EXDEV)),
        (
            "/path/a@XXX.service",
            "/other/b@YYY.service",
            Err(Errno::EXDEV),
        ),
        (
            "/path/a@XXX.service",
            "/other/b@YYY.socket",
            Err(Errno::EXDEV),
        ),
        (
            "/path/a@.service",
            "/other/b@YYY.service",
            Err(Errno::EXDEV),
        ),
        ("/path/a@XXX.service", "/other/b@XXX.service", Ok(())),
        ("/path/a@XXX.service", "/other/b@.service", Ok(())),
        ("/path/a@.service", "/other/b.service", Err(Errno::EXDEV)),
        ("/path/a.service", "/other/b@.service", Err(Errno::EXDEV)),
        ("/path/a@.slice", "/other/b.slice", Err(Errno::EINVAL)),
        ("/path/a.slice", "/other/b.slice", Err(Errno::EINVAL)),
        ("/path/a.service", "/other/a.service", Err(Errno::ELOOP)),
    ] {
        assert_eq!(
            unit_validate_alias_symlink_or_warn(LOG_INFO, src, dst),
            expected,
            "{src} → {dst}"
        );
    }
}

#[test]
fn symlink_names_are_compatible_with_the_same_unit() {
    for (symlink, target, propagation, expected) in [
        ("a.service", "a.service", false, true),
        ("a.service", "b.service", false, false),
        ("a@.service", "a@.service", false, false),
        ("a@.service", "a@.service", true, true),
        ("a@x.service", "a@.service", false, true),
        ("a@x.service", "b@.service", false, false),
        ("a@x.service", "a@x.service", false, true),
        ("a@x.service", "a@y.service", false, false),
        ("invalid", "invalid", false, false),
    ] {
        assert_eq!(
            unit_symlink_name_compatible(symlink, target, propagation),
            expected,
            "{symlink} → {target}"
        );
    }
}

struct Root {
    dir: String,
    lp: LookupPaths,
}

impl Root {
    fn new() -> Self {
        let dir = crate::tmpfile_util::mkdtemp_malloc(None).unwrap();
        // The variable that overrides the search path must not count.
        let mut lp =
            lookup_paths_init(RuntimeScope::System, LookupPathsFlags::empty(), Some(&dir)).unwrap();
        lp.search_path = ["etc", "run", "usr/lib"]
            .iter()
            .map(|d| format!("{dir}/{d}/systemd/system"))
            .collect();
        for d in &lp.search_path {
            std::fs::create_dir_all(d).unwrap();
        }
        Self { dir, lp }
    }

    fn write(&self, path: &str) {
        std::fs::write(format!("{}/{path}", self.dir), "[Unit]\nDescription=x\n").unwrap();
    }

    fn symlink(&self, target: &str, path: &str) {
        std::os::unix::fs::symlink(target, format!("{}/{path}", self.dir)).unwrap();
    }

    fn mkdir(&self, path: &str) {
        std::fs::create_dir(format!("{}/{path}", self.dir)).unwrap();
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const LIB: &str = "usr/lib/systemd/system";
const ETC: &str = "etc/systemd/system";

fn sorted(names: IndexSet<String>) -> Vec<String> {
    let mut names: Vec<_> = names.into_iter().collect();
    names.sort();
    names
}

#[test]
fn names_and_files_are_mapped() {
    let root = Root::new();
    root.write(&format!("{LIB}/foo.service"));
    root.write(&format!("{LIB}/foo@.service"));
    root.write(&format!("{LIB}/foo@inst.service"));
    root.write(&format!("{LIB}/masked.service"));
    root.symlink("foo.service", &format!("{ETC}/foo-alias.service"));
    root.symlink(
        "/usr/lib/systemd/system/foo@.service",
        &format!("{ETC}/foo-alias@.service"),
    );
    root.symlink("/dev/null", &format!("{ETC}/masked.service"));
    root.symlink("missing.service", &format!("{ETC}/dangling.service"));
    root.symlink("loop2.service", &format!("{ETC}/loop1.service"));
    root.symlink("loop1.service", &format!("{ETC}/loop2.service"));
    root.symlink("foo.service", &format!("{ETC}/foo-alias.socket"));
    root.symlink("/opt/linked.service", &format!("{ETC}/linked.service"));
    root.write(&format!("{ETC}/not a unit"));
    root.mkdir(&format!("{ETC}/foo.service.d"));
    root.mkdir(&format!("{ETC}/service.d"));
    root.mkdir(&format!("{ETC}/other.d"));

    let (mut ids, mut names, mut cache) = (None, None, None);
    assert_eq!(
        unit_file_build_name_map(&root.lp, None, &mut ids, &mut names, Some(&mut cache)),
        Ok(true)
    );
    let (ids, names, cache) = (ids.unwrap(), names.unwrap(), cache.unwrap());

    let path = |p: &str| format!("{}/{p}", root.dir);
    assert_eq!(ids["foo.service"], path(&format!("{LIB}/foo.service")));
    assert_eq!(ids["foo-alias.service"], "foo.service");
    assert_eq!(
        ids["masked.service"],
        path(&format!("{ETC}/masked.service"))
    );
    assert_eq!(
        ids["linked.service"],
        path(&format!("{ETC}/linked.service"))
    );
    assert_eq!(ids["dangling.service"], "missing.service");
    assert!(!ids.contains_key("foo-alias.socket") && !ids.contains_key("not a unit"));
    assert!(cache.contains(&path(&format!("{ETC}/foo.service.d"))));
    assert!(cache.contains(&path(&format!("{ETC}/service.d"))));
    assert!(!cache.contains(&path(&format!("{ETC}/other.d"))));

    // What the C test program prints for the same files.
    let find = |name: &str| {
        let (fragment, l) = unit_file_find_fragment(&ids, &names, name, true)?;
        assert_eq!(
            unit_file_find_fragment(&ids, &names, name, false)?,
            (fragment, IndexSet::new())
        );
        Ok((
            fragment.map(|f| f[root.dir.len() + 1..].to_owned()),
            sorted(l),
        ))
    };
    for (name, fragment, expected) in [
        (
            "foo.service",
            Some("foo.service"),
            &["foo-alias.service", "foo.service"][..],
        ),
        (
            "foo-alias.service",
            Some("foo.service"),
            &["foo-alias.service", "foo.service"],
        ),
        (
            "foo@.service",
            Some("foo@.service"),
            &["foo-alias@.service", "foo@.service"],
        ),
        (
            "foo-alias@.service",
            Some("foo@.service"),
            &["foo-alias@.service", "foo@.service"],
        ),
        (
            "foo@bar.service",
            Some("foo@.service"),
            &["foo-alias@bar.service", "foo@.service", "foo@bar.service"],
        ),
        (
            "foo-alias@bar.service",
            Some("foo@.service"),
            &["foo-alias@bar.service", "foo@.service", "foo@bar.service"],
        ),
        (
            "foo@inst.service",
            Some("foo@inst.service"),
            &["foo@inst.service"],
        ),
        (
            "foo-alias@inst.service",
            Some("foo@.service"),
            &["foo-alias@inst.service", "foo@.service"],
        ),
        ("dangling.service", None, &["dangling.service"]),
        ("unknown.service", None, &["unknown.service"]),
    ] {
        let expected = (
            fragment.map(|f| format!("{LIB}/{f}")),
            strv_new(expected.iter().copied()),
        );
        let found = find(name).unwrap();
        assert_eq!(found, expected, "{name}");
    }
    assert_eq!(find("loop1.service"), Err(Errno::ELOOP));
    assert_eq!(find("invalid"), Err(Errno::EINVAL));
}

#[test]
fn the_cache_is_valid_until_a_directory_changes() {
    let root = Root::new();
    root.write(&format!("{LIB}/a.service"));
    let mut hash = 0;
    let (mut ids, mut names, mut cache) = (None, None, None);
    let mut build = |ids: &mut _, names: &mut _, cache: &mut _| {
        unit_file_build_name_map(&root.lp, Some(&mut hash), ids, names, Some(cache)).unwrap()
    };
    assert!(build(&mut ids, &mut names, &mut cache));
    assert!(!build(&mut ids, &mut names, &mut cache));

    // Not later than the granularity of file system timestamps.
    std::thread::sleep(std::time::Duration::from_millis(20));
    root.write(&format!("{ETC}/b.service"));
    assert!(build(&mut ids, &mut names, &mut cache));
    assert_eq!(ids.as_ref().unwrap().len(), 2);

    // Without a change of the directory only this file is forgotten.
    let path = format!("{}/{ETC}/b.service", root.dir);
    assert_eq!(
        unit_file_remove_from_name_map(
            &root.lp, &mut hash, &mut ids, &mut names, &mut cache, &path
        ),
        Ok(false)
    );
    assert_eq!(ids.unwrap().keys().collect::<Vec<_>>(), ["a.service"]);
    assert_eq!(names.unwrap()["a.service"], ["a.service"]);
    assert_eq!(cache.unwrap().len(), 1);
}

#[test]
fn runlevels_have_a_target() {
    in_initrd_force(false);
    assert_eq!(runlevel_to_target("unknown-runlevel"), None);
    assert_eq!(runlevel_to_target("3"), Some(SPECIAL_MULTI_USER_TARGET));
    assert_eq!(runlevel_to_target("rd.rescue"), None);

    in_initrd_force(true);
    assert_eq!(runlevel_to_target("rd.unknown-runlevel"), None);
    assert_eq!(runlevel_to_target("3"), None);
    assert_eq!(runlevel_to_target("rd.rescue"), Some(SPECIAL_RESCUE_TARGET));
    in_initrd_force(false);
}
