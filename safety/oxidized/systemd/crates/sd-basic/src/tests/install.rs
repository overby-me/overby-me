use super::*;
use crate::rm_rf::{RemoveFlags, rm_rf};
use crate::strv::strv_new;
use InstallChangeType as C;
use UnitFileFlags as F;
use UnitFilePresetMode as M;
use UnitFileState as S;

const SYSTEM: RuntimeScope = RuntimeScope::System;

struct Root(String);

impl Root {
    fn new() -> Self {
        let root = Self(crate::tmpfile_util::mkdtemp_malloc(None).unwrap());
        for dir in [
            "usr/lib/systemd/system-preset",
            "etc/systemd/system",
            "run/systemd/system",
            "opt",
        ] {
            std::fs::create_dir_all(root.path(&format!("/{dir}"))).unwrap();
        }
        root.write(
            &root.path("/usr/lib/systemd/system/multi-user.target"),
            "# pretty much empty",
        );
        root.write(
            &root.path("/usr/lib/systemd/system/graphical.target"),
            "# pretty much empty",
        );
        root
    }

    fn path(&self, path: &str) -> String {
        format!("{}{path}", self.0)
    }

    fn write(&self, path: &str, content: &str) {
        std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn symlink(&self, target: &str, path: &str) {
        std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, path).unwrap();
    }

    fn state(&self, name: &str) -> Result<S> {
        unit_file_get_state(SYSTEM, Some(&self.0), name)
    }

    fn enable(&self, flags: F, names: &[&str]) -> (Result<u32>, Vec<InstallChange>) {
        let mut changes = Vec::new();
        let names = strv_new(names.iter().copied());
        (
            unit_file_enable(SYSTEM, flags, Some(&self.0), &names, &mut changes),
            changes,
        )
    }

    fn reenable(&self, flags: F, names: &[&str]) -> (Result<u32>, Vec<InstallChange>) {
        let mut changes = Vec::new();
        let names = strv_new(names.iter().copied());
        (
            unit_file_reenable(SYSTEM, flags, Some(&self.0), &names, &mut changes),
            changes,
        )
    }

    fn disable(&self, flags: F, names: &[&str]) -> (Result<bool>, Vec<InstallChange>) {
        let mut changes = Vec::new();
        let names = strv_new(names.iter().copied());
        (
            unit_file_disable(SYSTEM, flags, Some(&self.0), &names, &mut changes),
            changes,
        )
    }

    fn mask(&self, flags: F, names: &[&str]) -> (Result, Vec<InstallChange>) {
        let mut changes = Vec::new();
        let names = strv_new(names.iter().copied());
        (
            unit_file_mask(SYSTEM, flags, Some(&self.0), &names, &mut changes),
            changes,
        )
    }

    fn unmask(&self, flags: F, names: &[&str]) -> (Result, Vec<InstallChange>) {
        let mut changes = Vec::new();
        let names = strv_new(names.iter().copied());
        (
            unit_file_unmask(SYSTEM, flags, Some(&self.0), &names, &mut changes),
            changes,
        )
    }

    fn link(&self, flags: F, names: &[&str]) -> (Result, Vec<InstallChange>) {
        let mut changes = Vec::new();
        let names = strv_new(names.iter().copied());
        (
            unit_file_link(SYSTEM, flags, Some(&self.0), &names, &mut changes),
            changes,
        )
    }

    fn revert(&self, names: &[&str]) -> (Result, Vec<InstallChange>) {
        let mut changes = Vec::new();
        let names = strv_new(names.iter().copied());
        (
            unit_file_revert(SYSTEM, Some(&self.0), &names, &mut changes),
            changes,
        )
    }

    fn preset(&self, flags: F, names: &[&str], mode: M) -> (Result<u32>, Vec<InstallChange>) {
        let mut changes = Vec::new();
        let names = strv_new(names.iter().copied());
        (
            unit_file_preset(SYSTEM, flags, Some(&self.0), &names, mode, &mut changes),
            changes,
        )
    }

    fn preset_all(&self, scope: RuntimeScope) -> (Result<u32>, Vec<InstallChange>) {
        let mut changes = Vec::new();
        (
            unit_file_preset_all(scope, F::empty(), Some(&self.0), M::Full, &mut changes),
            changes,
        )
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = rm_rf(&self.0, RemoveFlags::ROOT | RemoveFlags::PHYSICAL);
    }
}

fn sorted(l: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut l: Vec<_> = l.into_iter().collect();
    l.sort();
    l
}

fn paths(changes: &[InstallChange]) -> Vec<String> {
    sorted(changes.iter().map(|c| c.path.clone()))
}

#[test]
fn basic_mask_and_enable() {
    let t = Root::new();
    assert_eq!(t.state("a.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("b.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("c.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("d.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("e.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("f.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("g.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("h.service"), Err(Errno::ENOENT));
    let p = t.path("/usr/lib/systemd/system/a.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    assert!(t.state("a.service").is_ok());
    assert_eq!(t.state("a.service"), Ok(S::Disabled));
    let p = t.path("/usr/lib/systemd/system/b.service");
    t.symlink("a.service", &p);
    assert!(t.state("b.service").is_ok());
    assert_eq!(t.state("b.service"), Ok(S::Alias));
    let p = t.path("/usr/lib/systemd/system/c.service");
    t.symlink("/usr/lib/systemd/system/a.service", &p);
    assert!(t.state("c.service").is_ok());
    assert_eq!(t.state("c.service"), Ok(S::Alias));
    let p = t.path("/usr/lib/systemd/system/d.service");
    t.symlink("c.service", &p);
    // This one is interesting, as d follows a relative, then an absolute symlink
    assert!(t.state("d.service").is_ok());
    assert_eq!(t.state("d.service"), Ok(S::Alias));
    let (r, changes) = t.mask(F::empty(), &["a.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(changes[0].source.as_deref(), Some("/dev/null"));
    let p = t.path("/etc/systemd/system/a.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("a.service"), Ok(S::Masked));
    assert_eq!(t.state("b.service"), Ok(S::Masked));
    assert_eq!(t.state("c.service"), Ok(S::Masked));
    assert_eq!(t.state("d.service"), Ok(S::Masked));
    // Enabling a masked unit should fail!
    let (r, _) = t.enable(F::empty(), &["a.service"]);
    assert_eq!(r, Err(Errno::ERFKILL));
    let (r, changes) = t.unmask(F::empty(), &["a.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Unlink));
    let p = t.path("/etc/systemd/system/a.service");
    assert_eq!(changes[0].path, p);
    let (r, changes) = t.enable(F::empty(), &["a.service"]);
    assert_eq!(r, Ok(1));
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/a.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/a.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("a.service"), Ok(S::Enabled));
    assert_eq!(t.state("b.service"), Ok(S::Alias));
    assert_eq!(t.state("c.service"), Ok(S::Alias));
    assert_eq!(t.state("d.service"), Ok(S::Alias));
    // Enabling it again should succeed but be a NOP
    let (r, changes) = t.enable(F::empty(), &["a.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 0);
    let (r, changes) = t.disable(F::empty(), &["a.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Unlink));
    let p = t.path("/etc/systemd/system/multi-user.target.wants/a.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("a.service"), Ok(S::Disabled));
    assert_eq!(t.state("b.service"), Ok(S::Alias));
    assert_eq!(t.state("c.service"), Ok(S::Alias));
    assert_eq!(t.state("d.service"), Ok(S::Alias));
    // Disabling a disabled unit must succeed but be a NOP
    let (r, changes) = t.disable(F::empty(), &["a.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 0);
    // Let's enable this indirectly via a symlink
    let (r, changes) = t.enable(F::empty(), &["d.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/a.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/a.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("a.service"), Ok(S::Enabled));
    assert_eq!(t.state("b.service"), Ok(S::Alias));
    assert_eq!(t.state("c.service"), Ok(S::Alias));
    assert_eq!(t.state("d.service"), Ok(S::Alias));
    // Let's try to reenable
    let (r, changes) = t.reenable(F::empty(), &["b.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].result, Ok(C::Unlink));
    let p = t.path("/etc/systemd/system/multi-user.target.wants/a.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(changes[1].result, Ok(C::Symlink));
    assert_eq!(
        changes[1].source.as_deref(),
        Some("/usr/lib/systemd/system/a.service")
    );
    assert_eq!(changes[1].path, p);
    assert_eq!(t.state("a.service"), Ok(S::Enabled));
    assert_eq!(t.state("b.service"), Ok(S::Alias));
    assert_eq!(t.state("c.service"), Ok(S::Alias));
    assert_eq!(t.state("d.service"), Ok(S::Alias));
    // Test masking with relative symlinks
    let p = t.path("/usr/lib/systemd/system/e.service");
    t.symlink("../../../../../../dev/null", &p);
    assert!(t.state("e.service").is_ok());
    assert_eq!(t.state("e.service"), Ok(S::Masked));
    std::fs::remove_file(&p).unwrap();
    t.symlink("/usr/../dev/null", &p);
    assert!(t.state("e.service").is_ok());
    assert_eq!(t.state("e.service"), Ok(S::Masked));
    std::fs::remove_file(&p).unwrap();
    // Test enabling with unknown dependency target
    let p = t.path("/usr/lib/systemd/system/f.service");
    t.write(&p, "[Install]\nWantedBy=x.target\n");
    assert!(t.state("f.service").is_ok());
    assert_eq!(t.state("f.service"), Ok(S::Disabled));
    let (r, changes) = t.enable(F::empty(), &["f.service"]);
    assert_eq!(r, Ok(1));
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/f.service")
    );
    let p = t.path("/etc/systemd/system/x.target.wants/f.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(changes[1].result, Ok(C::DestinationNotPresent));
    let p = t.path("/usr/lib/systemd/system/f.service");
    assert_eq!(changes[1].source.as_ref(), Some(&p));
    assert_eq!(changes[1].path, "x.target");
    assert_eq!(t.state("f.service"), Ok(S::Enabled));
    /* Test enabling units with only Alias= (unit_file_enable should return > 0 to indicate we did
     * something, #33411) */
    let p = t.path("/etc/systemd/system/g.service");
    t.write(&p, "[Install]\nAlias=h.service\n");
    let (r, _) = t.enable(F::empty(), &["g.service"]);
    assert!(r.unwrap() > 0);
    assert_eq!(t.state("g.service"), Ok(S::Enabled));
    assert_eq!(t.state("h.service"), Ok(S::Alias));
}

#[test]
fn linked_units() {
    let t = Root::new();
    /*
     * We'll test three cases here:
     *
     * a) a unit file in /opt, that we use "systemctl link" and
     * "systemctl enable" on to make it available to the system
     *
     * b) a unit file in /opt, that is statically linked into
     * /usr/lib/systemd/system, that "enable" should work on
     * correctly.
     *
     * c) a unit file in /opt, that is linked into
     * /etc/systemd/system, and where "enable" should result in
     * -ELOOP, since using information from /etc to generate
     * information in /etc should not be allowed.
     */
    let p = t.path("/opt/linked.service");
    t.write(
        &p,
        "[Install]\nAlias=linked-alias.service\nWantedBy=multi-user.target\n",
    );
    let p = t.path("/opt/linked2.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    let p = t.path("/opt/linked3.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    assert_eq!(t.state("linked.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("linked2.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("linked3.service"), Err(Errno::ENOENT));
    let p = t.path("/usr/lib/systemd/system/linked2.service");
    t.symlink("/opt/linked2.service", &p);
    let p = t.path("/etc/systemd/system/linked3.service");
    t.symlink("/opt/linked3.service", &p);
    assert_eq!(t.state("linked.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("linked2.service"), Ok(S::Disabled));
    assert_eq!(t.state("linked3.service"), Ok(S::Linked));
    // First, let's link the unit into the search path
    let (r, changes) = t.link(F::empty(), &["/opt/linked.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(changes[0].source.as_deref(), Some("/opt/linked.service"));
    let p = t.path("/etc/systemd/system/linked.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("linked.service"), Ok(S::Linked));
    // Let's unlink it from the search path again
    let (r, changes) = t.disable(F::empty(), &["linked.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Unlink));
    let p = t.path("/etc/systemd/system/linked.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("linked.service"), Err(Errno::ENOENT));
    // Now, let's not just link it, but also enable it
    let (r, changes) = t.enable(F::empty(), &["/opt/linked.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 3);
    let p = t.path("/etc/systemd/system/multi-user.target.wants/linked.service");
    let q = t.path("/etc/systemd/system/linked.service");
    let s = t.path("/etc/systemd/system/linked-alias.service");
    for change in &changes {
        assert_eq!(change.result, Ok(C::Symlink));
        // The alias symlink should point within the search path.
        let source = if change.path == s {
            "/etc/systemd/system/linked.service"
        } else {
            "/opt/linked.service"
        };
        assert_eq!(change.source.as_deref(), Some(source));
    }
    assert_eq!(paths(&changes), sorted([p, q, s]));
    assert_eq!(t.state("linked.service"), Ok(S::Enabled));
    assert_eq!(t.state("linked-alias.service"), Ok(S::Alias));
    // And let's unlink it again
    let (r, changes) = t.disable(F::empty(), &["linked.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 3);
    let p = t.path("/etc/systemd/system/multi-user.target.wants/linked.service");
    let q = t.path("/etc/systemd/system/linked.service");
    let s = t.path("/etc/systemd/system/linked-alias.service");
    assert!(changes.iter().all(|c| c.result == Ok(C::Unlink)));
    assert_eq!(paths(&changes), sorted([p, q, s]));
    assert_eq!(t.state("linked.service"), Err(Errno::ENOENT));
    let (r, changes) = t.enable(F::empty(), &["linked2.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 2);
    let p = t.path("/etc/systemd/system/multi-user.target.wants/linked2.service");
    let q = t.path("/etc/systemd/system/linked2.service");
    for change in &changes {
        assert_eq!(change.result, Ok(C::Symlink));
        assert_eq!(change.source.as_deref(), Some("/opt/linked2.service"));
    }
    assert_eq!(paths(&changes), sorted([p, q]));
    let (r, changes) = t.enable(F::empty(), &["linked3.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert!(changes[0].path.starts_with(&t.0));
    assert!(changes[0].path.ends_with("linked3.service"));
    assert_eq!(changes[0].source.as_deref(), Some("/opt/linked3.service"));
}

#[test]
fn default() {
    let t = Root::new();
    let p = t.path("/usr/lib/systemd/system/test-default-real.target");
    t.write(&p, "# pretty much empty");
    let p = t.path("/usr/lib/systemd/system/test-default.target");
    t.symlink("test-default-real.target", &p);
    assert_eq!(
        unit_file_get_default(SYSTEM, Some(&t.0)),
        Err(Errno::ENOENT)
    );
    let mut changes = Vec::new();
    let r = unit_file_set_default(
        SYSTEM,
        F::empty(),
        Some(&t.0),
        "idontexist.target",
        &mut changes,
    );
    assert_eq!(r, Err(Errno::ENOENT));
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Err(Errno::ENOENT));
    assert_eq!(changes[0].path, "idontexist.target");
    assert_eq!(
        unit_file_get_default(SYSTEM, Some(&t.0)),
        Err(Errno::ENOENT)
    );
    let mut changes = Vec::new();
    unit_file_set_default(
        SYSTEM,
        F::empty(),
        Some(&t.0),
        "test-default.target",
        &mut changes,
    )
    .unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/test-default-real.target")
    );
    let p = t.path("/etc/systemd/system/default.target");
    assert_eq!(changes[0].path, p);
    assert_eq!(
        unit_file_get_default(SYSTEM, Some(&t.0)).as_deref(),
        Ok("test-default-real.target")
    );
}

#[test]
fn add_dependency() {
    let t = Root::new();
    let p = t.path("/usr/lib/systemd/system/real-add-dependency-test-target.target");
    t.write(&p, "# pretty much empty");
    let p = t.path("/usr/lib/systemd/system/add-dependency-test-target.target");
    t.symlink("real-add-dependency-test-target.target", &p);
    let p = t.path("/usr/lib/systemd/system/real-add-dependency-test-service.service");
    t.write(&p, "# pretty much empty");
    let p = t.path("/usr/lib/systemd/system/add-dependency-test-service.service");
    t.symlink("real-add-dependency-test-service.service", &p);
    let mut changes = Vec::new();
    let names = strv_new(["add-dependency-test-service.service"]);
    unit_file_add_dependency(
        SYSTEM,
        F::empty(),
        Some(&t.0),
        &names,
        "add-dependency-test-target.target",
        UnitDependency::Wants,
        &mut changes,
    )
    .unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/real-add-dependency-test-service.service")
    );
    let p = t.path("/etc/systemd/system/real-add-dependency-test-target.target.wants/real-add-dependency-test-service.service");
    assert_eq!(changes[0].path, p);
}

#[test]
fn template_enable() {
    let t = Root::new();
    assert_eq!(t.state("template@.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("template@def.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("template@foo.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("template-symlink@foo.service"), Err(Errno::ENOENT));
    let p = t.path("/usr/lib/systemd/system/template@.service");
    t.write(
        &p,
        "[Install]\nDefaultInstance=def\nWantedBy=multi-user.target\n",
    );
    let p = t.path("/usr/lib/systemd/system/template-symlink@.service");
    t.symlink("template@.service", &p);
    assert_eq!(t.state("template@.service"), Ok(S::Disabled));
    assert_eq!(t.state("template@def.service"), Ok(S::Disabled));
    assert_eq!(t.state("template@foo.service"), Ok(S::Disabled));
    assert_eq!(t.state("template-symlink@.service"), Ok(S::Alias));
    assert_eq!(t.state("template-symlink@def.service"), Ok(S::Disabled));
    assert_eq!(t.state("template-symlink@foo.service"), Ok(S::Disabled));
    let (r, changes) = t.enable(F::empty(), &["template@.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/template@.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/template@def.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("template@.service"), Ok(S::Enabled));
    assert_eq!(t.state("template@def.service"), Ok(S::Enabled));
    assert_eq!(t.state("template@foo.service"), Ok(S::Disabled));
    assert_eq!(t.state("template-symlink@.service"), Ok(S::Alias));
    assert_eq!(t.state("template-symlink@def.service"), Ok(S::Enabled));
    assert_eq!(t.state("template-symlink@foo.service"), Ok(S::Disabled));
    let (r, changes) = t.disable(F::empty(), &["template@.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Unlink));
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("template@.service"), Ok(S::Disabled));
    assert_eq!(t.state("template@def.service"), Ok(S::Disabled));
    assert_eq!(t.state("template@foo.service"), Ok(S::Disabled));
    assert_eq!(t.state("template-symlink@.service"), Ok(S::Alias));
    assert_eq!(t.state("template-symlink@def.service"), Ok(S::Disabled));
    assert_eq!(t.state("template-symlink@foo.service"), Ok(S::Disabled));
    let (r, changes) = t.enable(F::empty(), &["template@foo.service"]);
    r.unwrap();
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/template@.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/template@foo.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("template@.service"), Ok(S::Indirect));
    assert_eq!(t.state("template@def.service"), Ok(S::Disabled));
    assert_eq!(t.state("template@foo.service"), Ok(S::Enabled));
    assert_eq!(t.state("template-symlink@foo.service"), Ok(S::Enabled));
    assert_eq!(t.state("template-symlink@def.service"), Ok(S::Disabled));
    assert_eq!(t.state("template-symlink@foo.service"), Ok(S::Enabled));
    let (r, changes) = t.disable(F::empty(), &["template@foo.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Unlink));
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("template@.service"), Ok(S::Disabled));
    assert_eq!(t.state("template@def.service"), Ok(S::Disabled));
    assert_eq!(t.state("template@foo.service"), Ok(S::Disabled));
    assert_eq!(t.state("template@quux.service"), Ok(S::Disabled));
    assert_eq!(t.state("template-symlink@.service"), Ok(S::Alias));
    assert_eq!(t.state("template-symlink@def.service"), Ok(S::Disabled));
    assert_eq!(t.state("template-symlink@foo.service"), Ok(S::Disabled));
    assert_eq!(t.state("template-symlink@quux.service"), Ok(S::Disabled));
    let (r, changes) = t.enable(F::empty(), &["template-symlink@quux.service"]);
    r.unwrap();
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/template@.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/template@quux.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("template@.service"), Ok(S::Indirect));
    assert_eq!(t.state("template@def.service"), Ok(S::Disabled));
    assert_eq!(t.state("template@foo.service"), Ok(S::Disabled));
    assert_eq!(t.state("template@quux.service"), Ok(S::Enabled));
    assert_eq!(t.state("template-symlink@.service"), Ok(S::Alias));
    assert_eq!(t.state("template-symlink@def.service"), Ok(S::Disabled));
    assert_eq!(t.state("template-symlink@foo.service"), Ok(S::Disabled));
    assert_eq!(t.state("template-symlink@quux.service"), Ok(S::Enabled));
}

#[test]
fn indirect() {
    let t = Root::new();
    assert_eq!(t.state("indirecta.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("indirectb.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("indirectc.service"), Err(Errno::ENOENT));
    let p = t.path("/usr/lib/systemd/system/indirecta.service");
    t.write(&p, "[Install]\nAlso=indirectb.service\n");
    let p = t.path("/usr/lib/systemd/system/indirectb.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    let p = t.path("/usr/lib/systemd/system/indirectc.service");
    t.symlink("indirecta.service", &p);
    assert_eq!(t.state("indirecta.service"), Ok(S::Indirect));
    assert_eq!(t.state("indirectb.service"), Ok(S::Disabled));
    assert_eq!(t.state("indirectc.service"), Ok(S::Alias));
    let (r, changes) = t.enable(F::empty(), &["indirectc.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/indirectb.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/indirectb.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("indirecta.service"), Ok(S::Indirect));
    assert_eq!(t.state("indirectb.service"), Ok(S::Enabled));
    assert_eq!(t.state("indirectc.service"), Ok(S::Alias));
    let (r, changes) = t.disable(F::empty(), &["indirectc.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Unlink));
    let p = t.path("/etc/systemd/system/multi-user.target.wants/indirectb.service");
    assert_eq!(changes[0].path, p);
}

#[test]
fn preset_and_list() {
    let t = Root::new();
    assert_eq!(t.state("preset-yes.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("preset-no.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("preset-ignore.service"), Err(Errno::ENOENT));
    let p = t.path("/usr/lib/systemd/system/preset-yes.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    let p = t.path("/usr/lib/systemd/system/preset-no.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    let p = t.path("/usr/lib/systemd/system/preset-ignore.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    let p = t.path("/usr/lib/systemd/system-preset/test.preset");
    t.write(&p, "enable *-yes.*\nignore *-ignore.*\ndisable *\n");
    assert_eq!(t.state("preset-yes.service"), Ok(S::Disabled));
    assert_eq!(t.state("preset-no.service"), Ok(S::Disabled));
    assert_eq!(t.state("preset-ignore.service"), Ok(S::Disabled));
    let (r, changes) = t.preset(F::empty(), &["preset-yes.service"], M::Full);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/preset-yes.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/preset-yes.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("preset-yes.service"), Ok(S::Enabled));
    assert_eq!(t.state("preset-no.service"), Ok(S::Disabled));
    assert_eq!(t.state("preset-ignore.service"), Ok(S::Disabled));
    let (r, changes) = t.disable(F::empty(), &["preset-yes.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Unlink));
    let p = t.path("/etc/systemd/system/multi-user.target.wants/preset-yes.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("preset-yes.service"), Ok(S::Disabled));
    assert_eq!(t.state("preset-no.service"), Ok(S::Disabled));
    assert_eq!(t.state("preset-ignore.service"), Ok(S::Disabled));
    let (r, changes) = t.preset(F::empty(), &["preset-no.service"], M::Full);
    r.unwrap();
    assert_eq!(changes.len(), 0);
    assert_eq!(t.state("preset-yes.service"), Ok(S::Disabled));
    assert_eq!(t.state("preset-no.service"), Ok(S::Disabled));
    assert_eq!(t.state("preset-ignore.service"), Ok(S::Disabled));
    let (r, changes) = t.preset_all(SYSTEM);
    r.unwrap();
    assert!(!changes.is_empty());
    let p = t.path("/etc/systemd/system/multi-user.target.wants/preset-yes.service");
    for change in &changes {
        if change.result == Ok(C::Symlink) {
            assert_eq!(
                change.source.as_deref(),
                Some("/usr/lib/systemd/system/preset-yes.service")
            );
            assert_eq!(change.path, p);
        } else {
            assert_eq!(change.result, Ok(C::Unlink));
        }
    }
    assert_eq!(t.state("preset-yes.service"), Ok(S::Enabled));
    assert_eq!(t.state("preset-no.service"), Ok(S::Disabled));
    assert_eq!(t.state("preset-ignore.service"), Ok(S::Disabled));
    let l = unit_file_get_list(SYSTEM, Some(&t.0), &[], &[]).unwrap();
    for (name, f) in &l {
        assert!(f.path.ends_with(name));
        assert_eq!(t.state(name), Ok(f.state));
        assert!(matches!(
            f.state,
            S::Enabled | S::Disabled | S::Static | S::Indirect | S::Alias
        ));
    }
    assert_eq!(l["preset-yes.service"].state, S::Enabled);
    assert_eq!(
        l["preset-yes.service"].path,
        t.path("/usr/lib/systemd/system/preset-yes.service")
    );
    assert_eq!(l["preset-no.service"].state, S::Disabled);
    assert_eq!(
        l["preset-no.service"].path,
        t.path("/usr/lib/systemd/system/preset-no.service")
    );

    let filtered = unit_file_get_list(
        SYSTEM,
        Some(&t.0),
        &strv_new(["enabled"]),
        &strv_new(["preset-*"]),
    )
    .unwrap();
    assert_eq!(filtered.keys().collect::<Vec<_>>(), ["preset-yes.service"]);
    let (r, _) = t.enable(F::empty(), &["preset-ignore.service"]);
    r.unwrap();
    let (r, _) = t.preset(F::empty(), &["preset-ignore.service"], M::Full);
    r.unwrap();
    assert_eq!(t.state("preset-ignore.service"), Ok(S::Enabled));
}

#[test]
fn revert() {
    let t = Root::new();
    assert_eq!(t.state("xx.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("yy.service"), Err(Errno::ENOENT));
    let p = t.path("/usr/lib/systemd/system/xx.service");
    t.write(&p, "# Empty\n");
    assert!(t.state("xx.service").is_ok());
    assert_eq!(t.state("xx.service"), Ok(S::Static));
    // Initially there's nothing to revert
    let (r, changes) = t.revert(&["xx.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 0);
    let p = t.path("/etc/systemd/system/xx.service");
    t.write(&p, "# Empty override\n");
    // Revert the override file
    let (r, changes) = t.revert(&["xx.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Unlink));
    assert_eq!(changes[0].path, p);
    let p = t.path("/etc/systemd/system/xx.service.d/dropin.conf");
    t.write(&p, "# Empty dropin\n");
    // Revert the dropin file
    let (r, changes) = t.revert(&["xx.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].result, Ok(C::Unlink));
    assert_eq!(changes[0].path, p);
    let p = t.path("/etc/systemd/system/xx.service.d");
    assert_eq!(changes[1].result, Ok(C::Unlink));
    assert_eq!(changes[1].path, p);
    /* Reverting only removes a unit file in /etc/ if there's another copy to fall back to, either below
     * /usr/ or written by a generator. Check that a generated copy counts too, when --root= is specified. */
    let p = t.path("/run/systemd/generator/zz.service");
    t.write(&p, "# Empty\n");
    let p = t.path("/etc/systemd/system/zz.service");
    t.write(&p, "# Empty override\n");
    let (r, changes) = t.revert(&["zz.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Unlink));
    assert_eq!(changes[0].path, p);
    std::fs::remove_file(t.path("/run/systemd/generator/zz.service")).unwrap();
}

#[test]
fn preset_order() {
    let t = Root::new();
    assert_eq!(t.state("prefix-1.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("prefix-2.service"), Err(Errno::ENOENT));
    let p = t.path("/usr/lib/systemd/system/prefix-1.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    let p = t.path("/usr/lib/systemd/system/prefix-2.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    let p = t.path("/usr/lib/systemd/system-preset/test.preset");
    t.write(
        &p,
        "enable prefix-1.service\ndisable prefix-*.service\nenable prefix-2.service\n",
    );
    assert_eq!(t.state("prefix-1.service"), Ok(S::Disabled));
    assert_eq!(t.state("prefix-2.service"), Ok(S::Disabled));
    let (r, changes) = t.preset(F::empty(), &["prefix-1.service"], M::Full);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/prefix-1.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/prefix-1.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("prefix-1.service"), Ok(S::Enabled));
    assert_eq!(t.state("prefix-2.service"), Ok(S::Disabled));
    let (r, changes) = t.preset(F::empty(), &["prefix-2.service"], M::Full);
    r.unwrap();
    assert_eq!(changes.len(), 0);
    assert_eq!(t.state("prefix-1.service"), Ok(S::Enabled));
    assert_eq!(t.state("prefix-2.service"), Ok(S::Disabled));
}

#[test]
fn static_instance() {
    let t = Root::new();
    assert_eq!(t.state("static-instance@.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("static-instance@foo.service"), Err(Errno::ENOENT));
    let p = t.path("/usr/lib/systemd/system/static-instance@.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    assert_eq!(t.state("static-instance@.service"), Ok(S::Disabled));
    assert_eq!(t.state("static-instance@foo.service"), Ok(S::Disabled));
    let p = t.path("/usr/lib/systemd/system/static-instance@foo.service");
    t.symlink("static-instance@.service", &p);
    assert_eq!(t.state("static-instance@.service"), Ok(S::Disabled));
    assert_eq!(t.state("static-instance@foo.service"), Ok(S::Static));
}

#[test]
fn with_dropin() {
    let t = Root::new();
    assert_eq!(t.state("with-dropin-1.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("with-dropin-2.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("with-dropin-3.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("with-dropin-4a.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("with-dropin-4b.service"), Err(Errno::ENOENT));
    let p = t.path("/usr/lib/systemd/system/with-dropin-1.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    let p = t.path("/usr/lib/systemd/system/with-dropin-1.service.d/dropin.conf");
    t.write(&p, "[Install]\nWantedBy=graphical.target\n");
    assert_eq!(t.state("with-dropin-1.service"), Ok(S::Disabled));
    let p = t.path("/etc/systemd/system/with-dropin-2.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    let p = t.path("/usr/lib/systemd/system/with-dropin-2.service.d/dropin.conf");
    t.write(&p, "[Install]\nWantedBy=graphical.target\n");
    assert_eq!(t.state("with-dropin-2.service"), Ok(S::Disabled));
    let p = t.path("/usr/lib/systemd/system/with-dropin-3.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    let p = t.path("/etc/systemd/system/with-dropin-3.service.d/dropin.conf");
    t.write(&p, "[Install]\nWantedBy=graphical.target\n");
    assert_eq!(t.state("with-dropin-3.service"), Ok(S::Disabled));
    let p = t.path("/usr/lib/systemd/system/with-dropin-4a.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    let p = t.path("/etc/systemd/system/with-dropin-4a.service.d/dropin.conf");
    t.write(&p, "[Install]\nAlso=with-dropin-4b.service\n");
    assert_eq!(t.state("with-dropin-4a.service"), Ok(S::Disabled));
    let p = t.path("/usr/lib/systemd/system/with-dropin-4b.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    assert_eq!(t.state("with-dropin-4b.service"), Ok(S::Disabled));
    let (r, changes) = t.enable(F::empty(), &["with-dropin-1.service"]);
    assert_eq!(r, Ok(1));
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(changes[1].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/with-dropin-1.service")
    );
    assert_eq!(
        changes[1].source.as_deref(),
        Some("/usr/lib/systemd/system/with-dropin-1.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/with-dropin-1.service");
    assert_eq!(changes[0].path, p);
    let p = t.path("/etc/systemd/system/graphical.target.wants/with-dropin-1.service");
    assert_eq!(changes[1].path, p);
    let (r, changes) = t.enable(F::empty(), &["with-dropin-2.service"]);
    assert_eq!(r, Ok(1));
    assert_eq!(t.state("with-dropin-2.service"), Ok(S::Enabled));
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(changes[1].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/etc/systemd/system/with-dropin-2.service")
    );
    assert_eq!(
        changes[1].source.as_deref(),
        Some("/etc/systemd/system/with-dropin-2.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/with-dropin-2.service");
    assert_eq!(changes[0].path, p);
    let p = t.path("/etc/systemd/system/graphical.target.wants/with-dropin-2.service");
    assert_eq!(changes[1].path, p);
    let (r, changes) = t.enable(F::empty(), &["with-dropin-3.service"]);
    assert_eq!(r, Ok(1));
    assert_eq!(t.state("with-dropin-3.service"), Ok(S::Enabled));
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(changes[1].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/with-dropin-3.service")
    );
    assert_eq!(
        changes[1].source.as_deref(),
        Some("/usr/lib/systemd/system/with-dropin-3.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/with-dropin-3.service");
    assert_eq!(changes[0].path, p);
    let p = t.path("/etc/systemd/system/graphical.target.wants/with-dropin-3.service");
    assert_eq!(changes[1].path, p);
    let (r, changes) = t.enable(F::empty(), &["with-dropin-4a.service"]);
    assert_eq!(r, Ok(2));
    assert_eq!(t.state("with-dropin-3.service"), Ok(S::Enabled));
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(changes[1].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/with-dropin-4a.service")
    );
    assert_eq!(
        changes[1].source.as_deref(),
        Some("/usr/lib/systemd/system/with-dropin-4b.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/with-dropin-4a.service");
    assert_eq!(changes[0].path, p);
    let p = t.path("/etc/systemd/system/multi-user.target.wants/with-dropin-4b.service");
    assert_eq!(changes[1].path, p);
    assert_eq!(t.state("with-dropin-1.service"), Ok(S::Enabled));
    assert_eq!(t.state("with-dropin-2.service"), Ok(S::Enabled));
    assert_eq!(t.state("with-dropin-3.service"), Ok(S::Enabled));
    assert_eq!(t.state("with-dropin-4a.service"), Ok(S::Enabled));
    assert_eq!(t.state("with-dropin-4b.service"), Ok(S::Enabled));
}

#[test]
fn with_dropin_template() {
    let t = Root::new();
    assert_eq!(t.state("with-dropin-1@.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("with-dropin-2@.service"), Err(Errno::ENOENT));
    assert_eq!(t.state("with-dropin-3@.service"), Err(Errno::ENOENT));
    let p = t.path("/usr/lib/systemd/system/with-dropin-1@.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    let p = t.path("/usr/lib/systemd/system/with-dropin-1@.service.d/dropin.conf");
    t.write(&p, "[Install]\nWantedBy=graphical.target\n");
    assert_eq!(t.state("with-dropin-1@.service"), Ok(S::Disabled));
    let p = t.path("/usr/lib/systemd/system/with-dropin-2@.service");
    t.write(&p, "[Install]\nWantedBy=multi-user.target\n");
    let p = t.path("/usr/lib/systemd/system/with-dropin-2@instance-1.service.d/dropin.conf");
    t.write(&p, "[Install]\nWantedBy=graphical.target\n");
    assert_eq!(t.state("with-dropin-2@.service"), Ok(S::Disabled));
    let p = t.path("/usr/lib/systemd/system/with-dropin-3@.service");
    t.write(
        &p,
        "[Install]\nDefaultInstance=instance-1\nWantedBy=multi-user.target\n",
    );
    let p = t.path("/usr/lib/systemd/system/with-dropin-3@.service.d/dropin.conf");
    t.write(&p, "[Install]\nDefaultInstance=instance-2\n");
    assert_eq!(t.state("with-dropin-3@.service"), Ok(S::Disabled));
    let (r, changes) = t.enable(F::empty(), &["with-dropin-1@instance-1.service"]);
    assert_eq!(r, Ok(1));
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(changes[1].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/with-dropin-1@.service")
    );
    assert_eq!(
        changes[1].source.as_deref(),
        Some("/usr/lib/systemd/system/with-dropin-1@.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/with-dropin-1@instance-1.service");
    assert_eq!(changes[0].path, p);
    let p = t.path("/etc/systemd/system/graphical.target.wants/with-dropin-1@instance-1.service");
    assert_eq!(changes[1].path, p);
    let (r, changes) = t.enable(F::empty(), &["with-dropin-2@instance-1.service"]);
    assert_eq!(r, Ok(1));
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(changes[1].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/with-dropin-2@.service")
    );
    assert_eq!(
        changes[1].source.as_deref(),
        Some("/usr/lib/systemd/system/with-dropin-2@.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/with-dropin-2@instance-1.service");
    assert_eq!(changes[0].path, p);
    let p = t.path("/etc/systemd/system/graphical.target.wants/with-dropin-2@instance-1.service");
    assert_eq!(changes[1].path, p);
    let (r, changes) = t.enable(F::empty(), &["with-dropin-2@instance-2.service"]);
    assert_eq!(r, Ok(1));
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/with-dropin-2@.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/with-dropin-2@instance-2.service");
    assert_eq!(changes[0].path, p);
    let (r, changes) = t.enable(F::empty(), &["with-dropin-3@.service"]);
    assert_eq!(r, Ok(1));
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    assert_eq!(
        changes[0].source.as_deref(),
        Some("/usr/lib/systemd/system/with-dropin-3@.service")
    );
    let p = t.path("/etc/systemd/system/multi-user.target.wants/with-dropin-3@instance-2.service");
    assert_eq!(changes[0].path, p);
    assert_eq!(t.state("with-dropin-1@instance-1.service"), Ok(S::Enabled));
    assert_eq!(t.state("with-dropin-2@instance-1.service"), Ok(S::Enabled));
    assert_eq!(t.state("with-dropin-2@instance-2.service"), Ok(S::Enabled));
    assert_eq!(t.state("with-dropin-3@instance-1.service"), Ok(S::Disabled));
    assert_eq!(t.state("with-dropin-3@instance-2.service"), Ok(S::Enabled));
}

#[test]
fn preset_multiple_instances() {
    let t = Root::new();
    // Set up template service files and preset file
    let p = t.path("/usr/lib/systemd/system/foo@.service");
    t.write(
        &p,
        "[Install]\nDefaultInstance=def\nWantedBy=multi-user.target\n",
    );
    assert_eq!(t.state("foo@.service"), Ok(S::Disabled));
    let p = t.path("/usr/lib/systemd/system-preset/test.preset");
    // The second line ensures the old functionality for templated units still works.
    t.write(
        &p,
        "enable foo@.service bar0 bar1 bartest\nenable emptylist@.service\ndisable *\n",
    );
    assert_eq!(t.state("foo@bar0.service"), Ok(S::Disabled));
    // Preset a single instantiated unit specified in the list
    let (r, changes) = t.preset(F::empty(), &["foo@bar0.service"], M::Full);
    r.unwrap();
    assert_eq!(t.state("foo@bar0.service"), Ok(S::Enabled));
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Symlink));
    let p = t.path("/etc/systemd/system/multi-user.target.wants/foo@bar0.service");
    assert_eq!(changes[0].path, p);
    let (r, changes) = t.disable(F::empty(), &["foo@bar0.service"]);
    r.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].result, Ok(C::Unlink));
    let p = t.path("/etc/systemd/system/multi-user.target.wants/foo@bar0.service");
    assert_eq!(changes[0].path, p);
    // Check for preset-all case, only instances on the list should be enabled, not including the default instance
    assert_eq!(t.state("foo@def.service"), Ok(S::Disabled));
    assert_eq!(t.state("foo@bar1.service"), Ok(S::Disabled));
    assert_eq!(t.state("foo@bartest.service"), Ok(S::Disabled));
    let (r, changes) = t.preset_all(SYSTEM);
    r.unwrap();
    assert!(!changes.is_empty());
    assert_eq!(t.state("foo@def.service"), Ok(S::Disabled));
    assert_eq!(t.state("foo@bar0.service"), Ok(S::Enabled));
    assert_eq!(t.state("foo@bar1.service"), Ok(S::Enabled));
    assert_eq!(t.state("foo@bartest.service"), Ok(S::Enabled));
}

#[test]
fn preset_scope() {
    // %U cannot be resolved in the global scope, where there is no user, and must not become the
    // one of root.
    let t = Root::new();
    t.write(
        &t.path("/usr/lib/systemd/user/scoped.service"),
        "[Install]\nWantedBy=target-%U.target\n",
    );
    t.write(
        &t.path("/usr/lib/systemd/user-preset/50-scoped.preset"),
        "enable scoped.service\n",
    );
    let link = t.path("/etc/systemd/user/target-0.target.wants/scoped.service");

    let mut changes = Vec::new();
    let names = strv_new(["scoped.service"]);
    let r = unit_file_preset(
        RuntimeScope::Global,
        F::empty(),
        Some(&t.0),
        &names,
        M::Full,
        &mut changes,
    );
    for (r, changes) in [(r, changes), t.preset_all(RuntimeScope::Global)] {
        assert_eq!(r, Err(Errno::EUNATCH));
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].result, Err(Errno::EUNATCH));
        assert_eq!(changes[0].path, "target-%U.target");
        assert!(!std::path::Path::new(&link).is_symlink());
    }
}

#[test]
fn aliases_have_to_fit_the_unit() {
    let info = |name: &str, default_instance: Option<&str>| {
        let mut info = InstallInfo::new(name, None, None, false);
        info.default_instance = default_instance.map(Into::into);
        info
    };
    let plain_service = info("plain.service", None);
    let bare_template = info("template1@.service", None);
    let di_template = info("template2@.service", Some("di"));
    let inst_template = info("template3@inst.service", None);
    let di_inst_template = info("template4@inst.service", Some("di"));

    for (info, alias, expected, updated) in [
        (&plain_service, "alias.service", Ok(()), None),
        (&plain_service, "alias.socket", Err(Errno::EXDEV), None),
        (&plain_service, "alias@.service", Err(Errno::EXDEV), None),
        (
            &plain_service,
            "alias@inst.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &plain_service,
            "foo.target.wants/plain.service",
            Ok(()),
            None,
        ),
        (
            &plain_service,
            "foo.target.wants/plain.socket",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &plain_service,
            "foo.target.wants/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &plain_service,
            "foo.target.wants/service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &plain_service,
            "foo.target.requires/plain.service",
            Ok(()),
            None,
        ),
        (
            &plain_service,
            "foo.target.requires/plain.socket",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &plain_service,
            "foo.target.requires/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &plain_service,
            "foo.target.requires/service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &plain_service,
            "asdf.requires/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &plain_service,
            "foo.target.upholds/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &plain_service,
            "foo.target.upholds/plain.socket",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &plain_service,
            "foo.target.upholds/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &plain_service,
            "foo.target.upholds/service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &plain_service,
            "foo.service/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &plain_service,
            "foo.target.conf/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (&bare_template, "alias.service", Err(Errno::EXDEV), None),
        (&bare_template, "alias.socket", Err(Errno::EXDEV), None),
        (&bare_template, "alias@.socket", Err(Errno::EXDEV), None),
        (&bare_template, "alias@inst.socket", Err(Errno::EXDEV), None),
        (&bare_template, "alias@.service", Ok(()), None),
        (&bare_template, "alias@inst.service", Ok(()), None),
        (
            &bare_template,
            "foo.target.wants/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &bare_template,
            "foo.target.wants/plain.socket",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &bare_template,
            "foo.target.wants/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &bare_template,
            "foo.target.wants/plain@foo.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &bare_template,
            "foo.target.wants/template1@foo.service",
            Ok(()),
            None,
        ),
        (
            &bare_template,
            "foo.target.wants/service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &bare_template,
            "foo.target.requires/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &bare_template,
            "foo.target.requires/plain.socket",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &bare_template,
            "foo.target.requires/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &bare_template,
            "foo.target.requires/template1@inst.service",
            Ok(()),
            None,
        ),
        (
            &bare_template,
            "foo.target.requires/service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &bare_template,
            "foo.target.conf/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &bare_template,
            "FOO@.target.requires/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &bare_template,
            "FOO@inst.target.requires/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &bare_template,
            "FOO@inst.target.requires/plain@inst.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &bare_template,
            "FOO@.target.requires/template1@.service",
            Ok(()),
            None,
        ),
        (
            &bare_template,
            "FOO@inst.target.requires/template1@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &bare_template,
            "FOO@inst.target.requires/template1@inst.service",
            Ok(()),
            None,
        ),
        (&di_template, "alias.service", Err(Errno::EXDEV), None),
        (&di_template, "alias.socket", Err(Errno::EXDEV), None),
        (&di_template, "alias@.socket", Err(Errno::EXDEV), None),
        (&di_template, "alias@inst.socket", Err(Errno::EXDEV), None),
        (&di_template, "alias@inst.service", Ok(()), None),
        (&di_template, "alias@.service", Ok(()), None),
        (&di_template, "alias@di.service", Ok(()), None),
        (
            &di_template,
            "foo.target.wants/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_template,
            "foo.target.wants/plain.socket",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_template,
            "foo.target.wants/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_template,
            "foo.target.wants/plain@di.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_template,
            "foo.target.wants/template2@di.service",
            Ok(()),
            None,
        ),
        (
            &di_template,
            "foo.target.wants/service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_template,
            "foo.target.requires/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_template,
            "foo.target.requires/plain.socket",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_template,
            "foo.target.requires/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_template,
            "foo.target.requires/plain@di.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_template,
            "foo.target.requires/plain@foo.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_template,
            "foo.target.requires/template2@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_template,
            "foo.target.requires/template2@di.service",
            Ok(()),
            None,
        ),
        (
            &di_template,
            "foo.target.requires/service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_template,
            "foo.target.conf/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (&inst_template, "alias.service", Err(Errno::EXDEV), None),
        (&inst_template, "alias.socket", Err(Errno::EXDEV), None),
        (&inst_template, "alias@.socket", Err(Errno::EXDEV), None),
        (&inst_template, "alias@inst.socket", Err(Errno::EXDEV), None),
        (&inst_template, "alias@inst.service", Ok(()), None),
        (
            &inst_template,
            "alias@.service",
            Ok(()),
            Some("alias@inst.service"),
        ),
        (&inst_template, "alias@di.service", Err(Errno::EXDEV), None),
        (
            &inst_template,
            "bar.target.wants/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "bar.target.wants/plain.socket",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "bar.target.wants/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "bar.target.wants/plain@di.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "bar.target.wants/plain@inst.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "bar.target.wants/template3@foo.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "bar.target.wants/template3@inst.service",
            Ok(()),
            None,
        ),
        (
            &inst_template,
            "bar.target.wants/service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "bar.target.requires/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "bar.target.requires/plain.socket",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "bar.target.requires/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "bar.target.requires/plain@di.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "bar.target.requires/plain@inst.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "bar.target.requires/template3@foo.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "bar.target.requires/template3@inst.service",
            Ok(()),
            None,
        ),
        (
            &inst_template,
            "bar.target.requires/service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "bar.target.conf/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "BAR@.target.requires/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "BAR@inst.target.requires/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "BAR@inst.target.requires/plain@inst.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "BAR@.target.requires/template3@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "BAR@inst.target.requires/template3@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &inst_template,
            "BAR@inst.target.requires/template3@inst.service",
            Ok(()),
            None,
        ),
        (
            &inst_template,
            "BAR@inst.target.requires/template3@ins2.service",
            Err(Errno::EXDEV),
            None,
        ),
        (&di_inst_template, "alias.service", Err(Errno::EXDEV), None),
        (&di_inst_template, "alias.socket", Err(Errno::EXDEV), None),
        (&di_inst_template, "alias@.socket", Err(Errno::EXDEV), None),
        (
            &di_inst_template,
            "alias@inst.socket",
            Err(Errno::EXDEV),
            None,
        ),
        (&di_inst_template, "alias@inst.service", Ok(()), None),
        (
            &di_inst_template,
            "alias@.service",
            Ok(()),
            Some("alias@inst.service"),
        ),
        (
            &di_inst_template,
            "alias@di.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.wants/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.wants/plain.socket",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.wants/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.wants/plain@di.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.wants/template4@foo.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.wants/template4@inst.service",
            Ok(()),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.wants/template4@di.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.wants/service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.requires/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.requires/plain.socket",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.requires/plain@.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.requires/plain@di.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.requires/plain@inst.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.requires/template4@foo.service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.requires/template4@inst.service",
            Ok(()),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.requires/service",
            Err(Errno::EXDEV),
            None,
        ),
        (
            &di_inst_template,
            "goo.target.conf/plain.service",
            Err(Errno::EXDEV),
            None,
        ),
    ] {
        let mut changes = Vec::new();
        let r = unit_file_verify_alias(info, alias, &mut changes);
        assert_eq!(
            r.as_ref().map(|_| ()),
            expected.as_ref().map(|_| ()),
            "{} {alias}",
            info.name
        );
        assert_eq!(
            r.ok().flatten().as_deref(),
            updated,
            "{} {alias}",
            info.name
        );
        match expected {
            Ok(()) => assert!(changes.is_empty()),
            Err(e) => assert_eq!((changes.len(), changes[0].result), (1, Err(e))),
        }
    }
    let mut changes = Vec::new();
    assert_eq!(
        unit_file_verify_alias(&plain_service, "plain.service", &mut changes),
        Err(Errno::ELOOP)
    );
    assert!(changes.is_empty());
}
