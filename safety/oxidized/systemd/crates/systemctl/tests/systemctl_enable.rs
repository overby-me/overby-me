//! `test/test-systemctl-enable.sh`: enables, disables and links unit files in a temporary root.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;

const MACHINE_ID: &str = "3dab8e2ce2a9462dbba48b2f4bd2ce4b";

struct Tree {
    root: PathBuf,
    /// $SYSTEMD_OS_RELEASE.
    os_release: Option<&'static str>,
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Paths are relative to the root if they are absolute, and to etc/systemd/system in it if not.
impl Tree {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("systemctl-test.{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        Self {
            root,
            os_release: None,
        }
    }

    fn path(&self, path: &str) -> PathBuf {
        match path.strip_prefix('/') {
            Some(p) => self.root.join(p),
            None => self.root.join("etc/systemd/system").join(path),
        }
    }

    /// Returns whether it was successful and what it printed.
    fn systemctl(&self, args: &[&str]) -> (bool, String) {
        let mut c = Command::new(env!("CARGO_BIN_EXE_systemctl"));
        c.arg(format!("--root={}", self.root.display())).args(args);
        // Or else it warns when the tests are run in a chroot.
        c.env("SYSTEMD_IN_CHROOT", "0").env("SYSTEMD_PAGER", "");
        if let Some(path) = self.os_release {
            c.env("SYSTEMD_OS_RELEASE", path);
        }
        let o = c.output().unwrap();
        eprintln!(
            "{args:?}: {}\n{}",
            o.status,
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(
            o.status.code().is_some_and(|c| c != 101),
            "{args:?} crashed"
        );
        (o.status.success(), String::from_utf8(o.stdout).unwrap())
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        let (ok, stdout) = self.systemctl(args);
        assert!(ok, "{args:?}");
        stdout
    }

    #[track_caller]
    fn fails(&self, args: &[&str]) {
        assert!(!self.systemctl(args).0, "{args:?}");
    }

    #[track_caller]
    fn link(&self, path: &str) {
        assert!(self.path(path).is_symlink(), "{path}");
    }

    #[track_caller]
    fn no_link(&self, path: &str) {
        assert!(!self.path(path).is_symlink(), "{path}");
    }

    #[track_caller]
    fn links_to(&self, path: &str, target: &str) {
        assert_eq!(
            fs::read_link(self.path(path)).ok(),
            Some(PathBuf::from(target)),
            "{path}"
        );
    }

    /// A dangling link is absent, too.
    #[track_caller]
    fn absent(&self, path: &str) {
        assert!(!self.path(path).exists(), "{path}");
    }

    #[track_caller]
    fn exists(&self, path: &str) {
        assert!(self.path(path).exists(), "{path}");
    }

    fn check_alias(&self, specifier: char, value: &str) -> bool {
        let unit = format!("[Install]\nAlias=target@{specifier}:%{specifier}.socket\n");
        self.write("some-some-link6@.socket", &unit);
        let link = self.path(&format!("target@{specifier}:{value}.socket"));
        self.systemctl(&["enable", "some-some-link6@.socket"]).0
            && fs::read_link(link)
                .is_ok_and(|t| t.as_os_str() == "/etc/systemd/system/some-some-link6@.socket")
    }

    #[track_caller]
    fn alias(&self, specifier: char, value: &str) {
        assert!(self.check_alias(specifier, value), "%{specifier}");
    }

    #[track_caller]
    fn no_alias(&self, specifier: char, value: &str) {
        assert!(!self.check_alias(specifier, value), "%{specifier}");
    }

    fn write(&self, path: &str, content: &str) {
        fs::write(self.path(path), content).unwrap();
    }

    fn append(&self, path: &str, content: &str) {
        let old = fs::read_to_string(self.path(path)).unwrap();
        self.write(path, &(old + content));
    }

    fn mkdir(&self, path: &str) {
        fs::create_dir_all(self.path(path)).unwrap();
    }

    fn symlink(&self, target: &str, path: &str) {
        symlink(target, self.path(path)).unwrap();
    }

    fn copy(&self, from: &str, to: &str) {
        fs::copy(self.path(from), self.path(to)).unwrap();
    }

    fn remove(&self, path: &str) {
        let _ = fs::remove_file(self.path(path));
    }
}

fn boot_id() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap()
        .trim()
        .replace('-', "")
}

fn short_hostname() -> String {
    let h = fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    h.trim().split('.').next().unwrap().to_owned()
}

fn kernel_release() -> String {
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap()
        .trim()
        .to_owned()
}

#[test]
fn systemctl_enable() {
    let mut t = Tree::new();

    // enable nonexistent
    t.fails(&["enable", "test1.service"]);

    // basic enablement
    t.mkdir("/etc/systemd/system");
    t.write(
        "test1.service",
        "[Install]\n\
         WantedBy=default.target\n\
         RequiredBy=special.target\n\
         ",
    );
    t.ok(&["enable", "test1.service"]);
    t.link("default.target.wants/test1.service");
    t.link("special.target.requires/test1.service");
    t.ok(&["reenable", "test1.service"]);
    t.link("default.target.wants/test1.service");
    t.link("special.target.requires/test1.service");
    t.ok(&["disable", "test1.service"]);
    t.no_link("default.target.wants/test1.service");
    t.no_link("special.target.requires/test1.service");

    // enable when link already exists
    // We don't read the symlink target, so it's OK for the symlink to point
    // to something else. We should just silently accept this.
    t.mkdir("default.target.wants");
    t.mkdir("special.target.requires");
    t.symlink(
        "/usr/lib/systemd/system/test1.service",
        "default.target.wants/test1.service",
    );
    t.symlink(
        "/usr/lib/systemd/system/test1.service",
        "special.target.requires/test1.service",
    );
    t.ok(&["enable", "test1.service"]);
    t.link("default.target.wants/test1.service");
    t.link("special.target.requires/test1.service");
    t.ok(&["reenable", "test1.service"]);
    t.link("default.target.wants/test1.service");
    t.link("special.target.requires/test1.service");
    t.ok(&["disable", "test1.service"]);
    t.no_link("default.target.wants/test1.service");
    t.no_link("special.target.requires/test1.service");

    // suffix guessing
    t.ok(&["enable", "test1"]);
    t.link("default.target.wants/test1.service");
    t.link("special.target.requires/test1.service");
    t.ok(&["reenable", "test1"]);
    t.link("default.target.wants/test1.service");
    t.link("special.target.requires/test1.service");
    t.ok(&["disable", "test1"]);
    t.absent("default.target.wants/test1.service");
    t.absent("special.target.requires/test1.service");

    // aliases
    t.append(
        "test1.service",
        "Alias=test1-goodalias.service\n\
         Alias=test1@badalias.service\n\
         Alias=test1-badalias.target\n\
         Alias=test1-badalias.socket\n\
         # we have a series of good, bad, and then good again\n\
         Alias=test1-goodalias2.service\n\
         ",
    );
    t.fails(&["enable", "test1"]);
    t.link("default.target.wants/test1.service");
    t.link("special.target.requires/test1.service");
    t.absent("test1-goodalias.service");
    t.link("test1-goodalias.service");
    t.absent("test1@badalias.service");
    t.absent("test1-badalias.target");
    t.absent("test1-badalias.socket");
    t.link("test1-goodalias2.service");

    // aliases in reenable
    t.fails(&["reenable", "test1"]);
    t.link("default.target.wants/test1.service");
    t.absent("test1-goodalias.service");
    t.link("test1-goodalias.service");
    t.absent("test1@badalias.service");
    t.absent("test1-badalias.target");
    t.absent("test1-badalias.socket");
    t.ok(&["disable", "test1"]);
    t.absent("default.target.wants/test1.service");
    t.absent("special.target.requires/test1.service");
    t.absent("test1-goodalias.service");

    // aliases when link already exists
    t.write(
        "test1a.service",
        "[Install]\n\
         Alias=test1a-alias.service\n\
         ",
    );
    t.symlink(
        "/usr/lib/systemd/system/test1a.service",
        "test1a-alias.service",
    );
    t.ok(&["enable", "test1a.service"]);
    t.link("test1a-alias.service");
    t.ok(&["disable", "test1a.service"]);
    t.no_link("test1a-alias.service");

    // also units
    t.write(
        "test2.socket",
        "[Install]\n\
         WantedBy=sockets.target\n\
         Also=test2.service\n\
         ",
    );
    t.write(
        "test2.service",
        "[Install]\n\
         WantedBy=default.target\n\
         Also=test2.socket\n\
         ",
    );
    t.ok(&["reenable", "test2.service"]);
    t.link("default.target.wants/test2.service");
    t.link("sockets.target.wants/test2.socket");
    t.ok(&["reenable", "test2.socket"]);
    t.link("default.target.wants/test2.service");
    t.link("sockets.target.wants/test2.socket");
    t.ok(&["disable", "test2.socket"]);
    t.absent("default.target.wants/test2.service");
    t.absent("sockets.target.wants/test2.socket");

    // link
    // File doesn't exist yet
    t.absent("/link1.path");
    t.fails(&["link", "/link1.path"]);
    t.absent("link1.path");
    t.write(
        "/link1.path",
        "[Install]\n\
         WantedBy=paths.target\n\
         ",
    );
    t.ok(&["link", "/link1.path"]);
    t.links_to("link1.path", "/link1.path");

    // link already linked same path
    t.ok(&["link", "/link1.path"]);
    t.links_to("link1.path", "/link1.path");

    // link already linked different path
    t.mkdir("/subdir");
    t.copy("/link1.path", "/subdir/link1.path");
    t.fails(&["link", "/subdir/link1.path"]);
    t.links_to("link1.path", "/link1.path");

    // link bad suffix
    t.copy("/link1.path", "/subdir/link1.suffix");
    t.fails(&["link", "/subdir/link1.suffix"]);
    t.absent("link1.suffix");

    // unlink by unit name
    t.ok(&["disable", "link1.path"]);
    t.absent("link1.path");

    // unlink by path
    t.ok(&["link", "/link1.path"]);
    t.link("link1.path");
    t.ok(&["disable", "/link1.path"]);
    t.absent("link1.path");

    // unlink by wrong path
    t.ok(&["link", "/link1.path"]);
    t.link("link1.path");
    t.ok(&["disable", "/subdir/link1.path"]);
    t.absent("link1.path");

    // link and enable
    t.ok(&["enable", "/link1.path"]);
    t.links_to("link1.path", "/link1.path");
    t.links_to("paths.target.wants/link1.path", "/link1.path");

    // enable already linked same path
    t.ok(&["enable", "/link1.path"]);
    t.links_to("link1.path", "/link1.path");
    t.links_to("paths.target.wants/link1.path", "/link1.path");

    // enable already linked different path
    t.fails(&["enable", "/subdir/link1.path"]);
    t.links_to("link1.path", "/link1.path");
    t.links_to("paths.target.wants/link1.path", "/link1.path");

    // enable bad suffix
    t.copy("/link1.path", "/subdir/link1.suffix");
    t.fails(&["enable", "/subdir/link1.suffix"]);
    t.absent("link1.suffix");
    t.absent("paths.target.wants/link1.suffix");

    // disable by unit name
    t.ok(&["disable", "link1.path"]);
    t.absent("link1.path");
    t.absent("paths.target.wants/link1.path");

    // disable by path
    t.ok(&["enable", "/link1.path"]);
    t.link("link1.path");
    t.link("paths.target.wants/link1.path");
    t.ok(&["disable", "/link1.path"]);
    t.absent("link1.path");
    t.absent("paths.target.wants/link1.path");

    // link and enable
    t.ok(&["link", "/link1.path"]);
    t.links_to("link1.path", "/link1.path");
    t.no_link("paths.target.wants/link1.path");
    t.ok(&["enable", "link1.path"]);
    t.links_to("link1.path", "/link1.path");
    t.links_to("paths.target.wants/link1.path", "/link1.path");
    t.ok(&["reenable", "link1.path"]);
    t.links_to("link1.path", "/link1.path");
    t.links_to("paths.target.wants/link1.path", "/link1.path");

    // link instance and enable
    t.write(
        "/link-instance@.service",
        "[Service]\n\
         ExecStart=true\n\
         [Install]\n\
         WantedBy=services.target\n\
         ",
    );
    t.ok(&["link", "/link-instance@.service"]);
    t.links_to("link-instance@.service", "/link-instance@.service");
    t.ok(&["enable", "link-instance@first.service"]);
    t.links_to("link-instance@first.service", "/link-instance@.service");
    t.links_to(
        "services.target.wants/link-instance@first.service",
        "/link-instance@.service",
    );
    t.ok(&["reenable", "link-instance@first.service"]);
    t.links_to("link-instance@first.service", "/link-instance@.service");
    t.links_to(
        "services.target.wants/link-instance@first.service",
        "/link-instance@.service",
    );
    t.ok(&["disable", "link-instance@first.service"]);
    t.no_link("link-instance@first.service");
    t.no_link("services.target.wants/link-instance@first.service");

    // manual link
    t.write(
        "/link3.suffix",
        "[Install]\n\
         WantedBy=services.target\n\
         ",
    );
    // We wouldn't create such a link ourselves, but it should accept it when present.
    t.symlink("/link3.suffix", "link3.service");
    t.ok(&["enable", "link3.service"]);
    t.links_to("link3.service", "/link3.suffix");
    t.links_to("services.target.wants/link3.service", "/link3.suffix");
    t.ok(&["disable", "link3.service"]);
    t.no_link("link3.service");
    t.no_link("services.target.wants/link3.service");

    // enable on masked
    t.symlink("/dev/null", "masked.service");
    t.fails(&["enable", "masked.service"]);
    t.fails(&["enable", "/etc/systemd/system/masked.service"]);

    // enable on masked alias
    t.link("masked.service");
    t.symlink("masked.service", "masked-alias.service");
    t.fails(&["enable", "masked-alias.service"]);
    t.fails(&["enable", "/etc/systemd/system/masked-alias.service"]);

    // issue 22000: link in subdirectory
    t.mkdir("myown.d");
    t.write(
        "link5-also.service",
        "[Install]\n\
         WantedBy=services.target\n\
         Also=link5.service\n\
         ",
    );
    t.write(
        "myown.d/link5.service",
        "[Install]\n\
         WantedBy=services.target\n\
         Also=link5-also.service\n\
         ",
    );
    t.fails(&["enable", "link5.service"]);
    t.no_link("services.target.wants/link5.service");
    t.no_link("services.target.wants/link5-also.service");
    t.ok(&["enable", "link5-also.service"]);
    t.no_link("services.target.wants/link5.service");
    t.links_to(
        "services.target.wants/link5-also.service",
        "/etc/systemd/system/link5-also.service",
    );

    // template enablement
    t.write(
        "templ1@.service",
        "[Install]\n\
         WantedBy=services.target\n\
         ",
    );
    // No instance here, this can't succeed.
    t.fails(&["enable", "templ1@.service"]);
    t.no_link("services.target.wants/templ1@.service");
    t.ok(&["enable", "templ1@one.service"]);
    t.no_link("services.target.wants/templ1@.service");
    t.links_to(
        "services.target.wants/templ1@one.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.ok(&["enable", "templ1@two.service"]);
    t.no_link("services.target.wants/templ1@.service");
    t.links_to(
        "services.target.wants/templ1@one.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.links_to(
        "services.target.wants/templ1@two.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.ok(&["reenable", "templ1@two.service"]);
    t.no_link("services.target.wants/templ1@.service");
    t.links_to(
        "services.target.wants/templ1@one.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.links_to(
        "services.target.wants/templ1@two.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.ok(&["disable", "templ1@one.service"]);
    t.no_link("services.target.wants/templ1@.service");
    t.no_link("services.target.wants/templ1@one.service");
    t.links_to(
        "services.target.wants/templ1@two.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.ok(&["disable", "templ1@two.service"]);
    t.no_link("services.target.wants/templ1@.service");
    t.no_link("services.target.wants/templ1@one.service");
    t.no_link("services.target.wants/templ1@two.service");

    // template enablement w/ default instance
    t.write(
        "templ1@.service",
        "[Install]\n\
         # check enablement with\n\
         WantedBy=services.target services.target\n\
         RequiredBy=other@templ1.target other@%p.target\n\
         DefaultInstance=333\n\
         ",
    );
    t.ok(&["enable", "templ1@.service"]);
    t.no_link("services.target.wants/templ1@.service");
    t.links_to(
        "services.target.wants/templ1@333.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.links_to(
        "other@templ1.target.requires/templ1@333.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.ok(&["enable", "templ1@one.service"]);
    t.no_link("services.target.wants/templ1@.service");
    t.links_to(
        "services.target.wants/templ1@333.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.links_to(
        "other@templ1.target.requires/templ1@333.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.links_to(
        "services.target.wants/templ1@one.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.links_to(
        "other@templ1.target.requires/templ1@one.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.ok(&["enable", "templ1@two.service"]);
    t.no_link("services.target.wants/templ1@.service");
    t.links_to(
        "services.target.wants/templ1@333.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.links_to(
        "other@templ1.target.requires/templ1@333.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.links_to(
        "services.target.wants/templ1@one.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.links_to(
        "other@templ1.target.requires/templ1@one.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.links_to(
        "services.target.wants/templ1@two.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.links_to(
        "other@templ1.target.requires/templ1@two.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.ok(&["disable", "templ1@one.service"]);
    t.no_link("services.target.wants/templ1@.service");
    t.links_to(
        "services.target.wants/templ1@333.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.links_to(
        "other@templ1.target.requires/templ1@333.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.no_link("services.target.wants/templ1@one.service");
    t.no_link("other@templ1.target.requires/templ1@one.service");
    t.links_to(
        "services.target.wants/templ1@two.service",
        "/etc/systemd/system/templ1@.service",
    );
    t.links_to(
        "other@templ1.target.requires/templ1@two.service",
        "/etc/systemd/system/templ1@.service",
    );
    // disable remaining links here
    t.ok(&["disable", "templ1@.service"]);
    t.no_link("services.target.wants/templ1@.service");
    t.no_link("services.target.wants/templ1@333.service");
    t.no_link("other@templ1.target.requires/templ1@333.service");
    t.no_link("services.target.wants/templ1@one.service");
    t.no_link("other@templ1.target.requires/templ1@one.service");
    t.no_link("services.target.wants/templ1@two.service");
    t.no_link("other@templ1.target.requires/templ1@two.service");

    // removal of relative enablement symlinks
    t.no_link("services.target.wants/templ1@.service");
    t.symlink(
        "../templ1@one.service",
        "services.target.wants/templ1@one.service",
    );
    t.symlink(
        "templ1@two.service",
        "services.target.wants/templ1@two.service",
    );
    t.symlink(
        "../templ1@.service",
        "services.target.wants/templ1@three.service",
    );
    t.symlink(
        "templ1@.service",
        "services.target.wants/templ1@four.service",
    );
    t.symlink(
        "/usr/lib/systemd/system/templ1@.service",
        "services.target.wants/templ1@five.service",
    );
    t.symlink(
        "/etc/systemd/system/templ1@.service",
        "services.target.wants/templ1@six.service",
    );
    t.symlink(
        "/run/system/templ1@.service",
        "services.target.wants/templ1@seven.service",
    );
    // this should remove all links
    t.ok(&["disable", "templ1@.service"]);
    t.no_link("services.target.wants/templ1@one.service");
    t.no_link("services.target.wants/templ1@two.service");
    t.no_link("services.target.wants/templ1@three.service");
    t.no_link("services.target.wants/templ1@four.service");
    t.no_link("services.target.wants/templ1@five.service");
    t.no_link("services.target.wants/templ1@six.service");
    t.no_link("services.target.wants/templ1@seven.service");

    // template enablement for another template
    t.write(
        "templ2@.service",
        "[Install]\n\
         RequiredBy=another-template@.target\n\
         ",
    );
    t.ok(&["enable", "templ2@.service"]);
    t.links_to(
        "another-template@.target.requires/templ2@.service",
        "/etc/systemd/system/templ2@.service",
    );
    t.ok(&["enable", "templ2@two.service"]);
    t.links_to(
        "another-template@.target.requires/templ2@.service",
        "/etc/systemd/system/templ2@.service",
    );
    t.links_to(
        "another-template@.target.requires/templ2@two.service",
        "/etc/systemd/system/templ2@.service",
    );
    t.ok(&["disable", "templ2@other.service"]);
    t.links_to(
        "another-template@.target.requires/templ2@.service",
        "/etc/systemd/system/templ2@.service",
    );
    t.links_to(
        "another-template@.target.requires/templ2@two.service",
        "/etc/systemd/system/templ2@.service",
    );
    t.ok(&["disable", "templ2@two.service"]);
    t.links_to(
        "another-template@.target.requires/templ2@.service",
        "/etc/systemd/system/templ2@.service",
    );
    t.no_link("another-template@.target.requires/templ2@two.service");
    t.ok(&["disable", "templ2@.service"]);
    t.no_link("another-template@.target.requires/templ2@.service");
    t.no_link("another-template@.target.requires/templ2@two.service");

    // aliases w/ and w/o instance
    t.absent("link4.service");
    t.write(
        "link4.service",
        "[Install]\n\
         Alias=link4.service\n\
         Alias=link4@.service\n\
         Alias=link4@inst.service\n\
         Alias=link4alias.service\n\
         Alias=link4alias2.service\n\
         ",
    );
    t.fails(&["enable", "link4.service"]);
    t.no_link("link4.service");
    t.no_link("link4@.service");
    t.no_link("link4@inst.service");
    t.links_to("link4alias.service", "/etc/systemd/system/link4.service");
    t.links_to("link4alias2.service", "/etc/systemd/system/link4.service");
    t.ok(&["disable", "link4.service"]);
    t.no_link("link4.service");
    t.no_link("link4@.service");
    t.no_link("link4@inst.service");
    t.no_link("link4alias.service");
    t.no_link("link4alias2.service");

    // systemctl enable on path to unit file
    t.write(
        "link4.service",
        "[Install]\n\
         Alias=link4alias.service\n\
         Alias=link4alias2.service\n\
         ",
    );
    // Apparently this works. I'm not sure what to think.
    t.ok(&["enable", "/etc/systemd/system/link4.service"]);
    t.no_link("link4.service");
    t.links_to("link4alias.service", "/etc/systemd/system/link4.service");
    t.links_to("link4alias2.service", "/etc/systemd/system/link4.service");
    t.ok(&["disable", "/etc/systemd/system/link4.service"]);
    t.no_link("link4.service");
    t.no_link("link4alias.service");
    t.no_link("link4alias2.service");

    // issue 661: enable on unit file
    t.absent("link5.service");
    t.write(
        "link5.service",
        "[Install]\n\
         Alias=link5.service\n\
         Alias=link5alias.service\n\
         Alias=link5alias2.service\n\
         ",
    );
    t.ok(&["enable", "link5.service"]);
    t.no_link("link5.service");
    t.links_to("link5alias.service", "/etc/systemd/system/link5.service");
    t.links_to("link5alias2.service", "/etc/systemd/system/link5.service");
    t.ok(&["disable", "link5.service"]);
    t.no_link("link5alias.service");
    t.no_link("link5alias2.service");

    // issue 661: link and enable on unit file
    t.absent("link5copy.service");
    t.write(
        "/link5copy.service",
        "[Install]\n\
         Alias=link5copy.service\n\
         Alias=link5alias.service\n\
         Alias=link5alias2.service\n\
         ",
    );
    t.absent("link5copy.service");
    t.ok(&["link", "/link5copy.service"]);
    t.links_to("link5copy.service", "/link5copy.service");
    t.no_link("link5alias.service");
    t.no_link("link5alias2.service");
    // we must create link5alias2 and link5alias as relative links to link5.service
    // When they are independent links to /link5.service, systemd doesn't know that
    // they are aliases, because we do not follow symlinks outside of the search paths.
    t.ok(&["disable", "link5copy.service"]);
    t.no_link("link5copy.service");
    t.no_link("link5alias.service");
    t.no_link("link5alias2.service");
    t.ok(&["enable", "/link5copy.service"]);
    t.links_to("link5copy.service", "/link5copy.service");
    t.links_to(
        "link5alias.service",
        "/etc/systemd/system/link5copy.service",
    );
    t.links_to(
        "link5alias2.service",
        "/etc/systemd/system/link5copy.service",
    );
    t.ok(&["disable", "link5copy.service"]);
    t.no_link("link5copy.service");
    t.no_link("link5alias.service");
    t.no_link("link5alias2.service");

    // issue 19437: plain templates in .wants/ or .requires/
    t.absent("link5@.path");
    t.write(
        "link5@.path",
        "[Install]\n\
         WantedBy=target5@.target\n\
         RequiredBy=target5@.target\n\
         WantedBy=target5@inst.target\n\
         RequiredBy=target5@inst.target\n\
         ",
    );
    t.ok(&["enable", "link5@.path"]);
    t.no_link("link5@.path");
    t.links_to(
        "target5@.target.wants/link5@.path",
        "/etc/systemd/system/link5@.path",
    );
    t.links_to(
        "target5@.target.requires/link5@.path",
        "/etc/systemd/system/link5@.path",
    );
    t.links_to(
        "target5@inst.target.wants/link5@.path",
        "/etc/systemd/system/link5@.path",
    );
    t.links_to(
        "target5@inst.target.requires/link5@.path",
        "/etc/systemd/system/link5@.path",
    );
    t.ok(&["disable", "link5@.path"]);
    t.no_link("link5@.path");
    t.no_link("target5@.target.wants/link5@.path");
    t.no_link("target5@.target.requires/link5@.path");
    t.no_link("target5@inst.target.wants/link5@.path");
    t.no_link("target5@inst.target.requires/link5@.path");

    // removal of symlinks not listed in [Install]
    // c.f. 66a19d85a533b15ed32f4066ec880b5a8c06babd
    t.absent("multilink.mount");
    t.write(
        "multilink.mount",
        "[Install]\n\
         WantedBy=multilink.target\n\
         ",
    );
    t.mkdir("default.target.wants");
    t.symlink("../multilink.mount", "default.target.wants/multilink.mount");
    t.symlink("../multilink.mount", "multilink-alias.mount");
    t.symlink("../multilink.mount", "multilink-badalias.service");
    t.ok(&["disable", "multilink.mount"]);
    t.exists("multilink.mount");
    t.no_link("default.target.wants/");
    t.no_link("multilink-alias.mount");
    t.no_link("multilink-badalias.service");

    // merge 20017: specifiers in the unit file
    t.absent("some-some-link6@.socket");
    // c.f. de61a04b188f81a85cdb5c64ddb4987dcd9d30d3
    // our architecture names are different than what uname -m returns.
    // Add something like 'systemd-detect-virt --print-architecture' and use it here.
    // So %a is not tested.
    t.absent("/etc/os-release");
    t.absent("/usr/lib/os-release");
    t.no_alias('A', "");
    t.no_alias('B', "");
    t.no_alias('M', "");
    t.no_alias('o', "");
    t.no_alias('w', "");
    t.no_alias('W', "");
    t.write(
        "/etc/os-release",
        "# empty\n\
         ",
    );
    t.alias('A', "");
    t.alias('B', "");
    t.alias('M', "");
    t.alias('o', "");
    t.alias('w', "");
    t.alias('W', "");
    t.write(
        "/etc/os-release",
        "ID='the-id'\n\
         VERSION_ID=39a\n\
         BUILD_ID=build-id\n\
         VARIANT_ID=wrong\n\
         VARIANT_ID=right\n\
         IMAGE_ID=\"foobar\"\n\
         IMAGE_VERSION='1-2-3'\n\
         ",
    );
    t.alias('A', "1-2-3");
    t.alias('B', "build-id");
    t.alias('M', "foobar");
    t.alias('o', "the-id");
    t.alias('w', "39a");
    t.alias('W', "right");
    t.alias('b', &boot_id());
    // Specifiers not available for [Install]
    t.no_alias('C', "");
    t.no_alias('E', "");
    t.no_alias('f', "");
    t.no_alias('h', "");
    t.no_alias('I', "");
    t.no_alias('J', "");
    t.no_alias('L', "");
    t.no_alias('P', "");
    t.no_alias('s', "");
    t.no_alias('S', "");
    t.no_alias('t', "");
    t.no_alias('T', "");
    t.no_alias('V', "");
    t.alias('g', "root");
    t.alias('G', "0");
    t.alias('u', "root");
    t.alias('U', "0");
    t.alias('i', "");
    t.alias('j', "link6");
    t.alias('l', &short_hostname());
    t.absent("/etc/machine-id");
    t.no_alias('m', "");
    t.write("/etc/machine-id", MACHINE_ID);
    t.alias('m', MACHINE_ID);
    t.alias('n', "some-some-link6@.socket");
    t.alias('N', "some-some-link6@");
    t.alias('p', "some-some-link6");
    if kernel_release()
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_.\\-".contains(&b))
    {
        t.alias('v', &kernel_release());
    }
    // % is not legal in unit name
    t.no_alias('%', "%");
    // %z is not defined
    t.no_alias('z', "z");

    // specifiers in WantedBy
    // We don't need to repeat all the tests. Let's do a basic check that specifier
    // expansion is performed.
    t.write(
        "some-some-link7.socket",
        "[Install]\n\
         WantedBy=target@%p.target\n\
         WantedBy=another-target@.target\n\
         RequiredBy=target2@%p.target\n\
         RequiredBy=another-target2@.target\n\
         ",
    );
    t.ok(&["enable", "some-some-link7.socket"]);
    t.links_to(
        "target@some-some-link7.target.wants/some-some-link7.socket",
        "/etc/systemd/system/some-some-link7.socket",
    );
    t.links_to(
        "another-target@.target.wants/some-some-link7.socket",
        "/etc/systemd/system/some-some-link7.socket",
    );
    t.links_to(
        "target2@some-some-link7.target.requires/some-some-link7.socket",
        "/etc/systemd/system/some-some-link7.socket",
    );
    t.links_to(
        "another-target2@.target.requires/some-some-link7.socket",
        "/etc/systemd/system/some-some-link7.socket",
    );
    t.ok(&["disable", "some-some-link7.socket"]);
    t.no_link("target@some-some-link7.target.wants/some-some-link7.socket");
    t.no_link("another-target@.target.wants/some-some-link7.socket");
    t.no_link("target2@some-some-link7.target.requires/some-some-link7.socket");
    t.no_link("another-target2@.target.requires/some-some-link7.socket");

    // specifiers in presets
    // Repeat the check above, but via 'systemctl preset' instead
    // of calling enable/disable directly. We reuse the same unit file, which is
    // currently disabled (no symlinks) from the block above.
    t.mkdir("/etc/systemd/system-preset");
    t.write(
        "/etc/systemd/system-preset/99-test.preset",
        "enable some-some-link7.socket\n\
         ",
    );
    t.ok(&["preset", "some-some-link7.socket"]);
    t.links_to(
        "target@some-some-link7.target.wants/some-some-link7.socket",
        "/etc/systemd/system/some-some-link7.socket",
    );
    t.links_to(
        "another-target@.target.wants/some-some-link7.socket",
        "/etc/systemd/system/some-some-link7.socket",
    );
    t.links_to(
        "target2@some-some-link7.target.requires/some-some-link7.socket",
        "/etc/systemd/system/some-some-link7.socket",
    );
    t.links_to(
        "another-target2@.target.requires/some-some-link7.socket",
        "/etc/systemd/system/some-some-link7.socket",
    );
    t.write(
        "/etc/systemd/system-preset/99-test.preset",
        "disable some-some-link7.socket\n\
         ",
    );
    t.ok(&["preset", "some-some-link7.socket"]);
    t.no_link("target@some-some-link7.target.wants/some-some-link7.socket");
    t.no_link("another-target@.target.wants/some-some-link7.socket");
    t.no_link("target2@some-some-link7.target.requires/some-some-link7.socket");
    t.no_link("another-target2@.target.requires/some-some-link7.socket");
    // Not testing preset-all here: $root has leftover units from earlier
    // sections that are deliberately invalid, and preset-all trips on those.
    // Clean up so later tests aren't affected by this preset file.
    t.remove("/etc/systemd/system-preset/99-test.preset");

    // SYSTEMD_OS_RELEASE relative to root
    // check that os-release overwriting works as expected with root
    t.exists("/etc/os-release");
    t.write(
        "/etc/os-release2",
        "ID='the-id2'\n\
         ",
    );
    t.os_release = Some("/etc/os-release2");
    t.alias('o', "the-id2");

    // is-enabled --full is relative to --root=
    t.mkdir("/usr/lib/systemd/system");
    t.write(
        "/usr/lib/systemd/system/rooted.service",
        "[Install]\n\
         WantedBy=multi-user.target\n\
         ",
    );
    t.ok(&["enable", "rooted.service"]);
    // Without --root= being passed on this inspects the host, which knows nothing about this unit.
    let s = t.ok(&["is-enabled", "--full", "rooted.service"]);
    let link = format!(
        "  {}/etc/systemd/system/multi-user.target.wants/rooted.service",
        t.root.display()
    );
    assert!(s.lines().any(|l| l == link), "{s}");
}
