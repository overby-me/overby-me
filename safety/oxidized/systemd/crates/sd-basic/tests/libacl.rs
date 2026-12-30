//! The tests of acl: scripts with commands and what each prints, most of them calls of setfacl and getfacl.
//! `$LIBACL_TESTS` is what `unit-tests/acl.nix` builds. The tools load libacl, and then the library of
//! `examples/acl_for_tests.rs`, which has ours in it. The other half needs root, as it asks the kernel whether some
//! other user may do something.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The script, how many commands it has, and which functions of ours the tools call in it
type Script = (&'static str, usize, &'static [&'static str]);

const READ: &[&str] = &["acl_get_file_at"];
const CHANGE: &[&str] = &["acl_calc_mask", "acl_get_file_at", "acl_set_file_at"];

const AS_USER: &[Script] = &[
    ("cp.run", 22, CHANGE),
    ("getfacl-lfs.run", 4, READ),
    ("getfacl-noacl.run", 22, READ),
    ("getfacl-recursive.run", 12, READ),
    ("malformed-restore.run", 13, READ),
    ("misc.run", 126, CHANGE),
    ("restore.run", 10, READ),
    ("sbits-restore.run", 17, READ),
    ("setfacl-X.run", 24, CHANGE),
    ("utf8-filenames.run", 7, READ),
];

const AS_ROOT: &[Script] = &[
    ("root/getfacl.run", 6, CHANGE),
    ("root/permissions.run", 102, CHANGE),
    ("root/restore.run", 11, READ),
    (
        "root/setfacl.run",
        38,
        &[
            "acl_calc_mask",
            "acl_get_file_at",
            "acl_set_file_at",
            "acl_to_any_text",
        ],
    ),
];

fn find(what: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let path = exe.ancestors().map(|d| d.join(what)).find(|p| p.exists());
    path.unwrap_or_else(|| panic!("{what} is not there, build it first"))
}

struct Directory(PathBuf);

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(scripts: &[Script]) {
    let tests = PathBuf::from(std::env::var_os("LIBACL_TESTS").expect("$LIBACL_TESTS is not set"));
    let ours = find("examples/libacl_for_tests.so");
    let dir = Directory(std::env::temp_dir().join(format!(
        "acl-{}-{}",
        scripts.len(),
        std::process::id()
    )));
    let d = &dir.0;
    for sub in ["", "lib", "users", "bin"] {
        std::fs::create_dir(d.join(sub)).unwrap();
    }
    // They write there, and other users read it.
    let copy = Command::new("cp")
        .args(["-r", "--no-preserve=mode,ownership"])
        .arg(tests.join("tests"))
        .arg(d)
        .status();
    assert!(copy.unwrap().success());
    for program in ["run", "sort-getfacl-output", "make-tree"] {
        std::fs::set_permissions(
            d.join("tests").join(program),
            PermissionsExt::from_mode(0o755),
        )
        .unwrap();
    }
    std::fs::set_permissions(d, PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::copy(ours, d.join("lib/libacl.so.1")).unwrap();
    for (from, to) in [("test.passwd", "passwd"), ("test.group", "group")] {
        std::fs::copy(d.join("tests").join(from), d.join("users").join(to)).unwrap();
    }
    let trace = d.join("trace");

    let mut failures = Vec::new();
    for (script, n, functions) in scripts {
        for with_ours in [false, true] {
            // Only for these tools, as others load libacl for other functions.
            let library = if with_ours {
                d.join("lib")
            } else {
                tests.join("lib")
            };
            for tool in ["getfacl", "setfacl"] {
                let wrapper = d.join("bin").join(tool);
                let text = format!(
                    "#!/bin/sh\nLD_LIBRARY_PATH={} exec {}/bin/{tool} \"$@\"\n",
                    library.display(),
                    tests.display()
                );
                std::fs::write(&wrapper, text).unwrap();
                std::fs::set_permissions(&wrapper, PermissionsExt::from_mode(0o755)).unwrap();
            }
            std::fs::write(&trace, "").unwrap();
            // Some commands run as another user.
            std::fs::set_permissions(&trace, PermissionsExt::from_mode(0o666)).unwrap();
            let path = format!(
                "{}:{}",
                d.join("bin").display(),
                std::env::var("PATH").unwrap()
            );
            let output = Command::new("perl")
                .arg(d.join("tests/run"))
                .arg(Path::new("tests").join(script))
                .current_dir(d)
                .env("PATH", path)
                .env("LC_ALL", "C")
                .env("LD_PRELOAD", tests.join("lib/libtestlookup.so"))
                .env("TESTLOOKUP", d.join("users"))
                .env("LIBACL_ORIGINAL", tests.join("lib/libacl.so.1"))
                .env("ACL_FOR_TESTS_TRACE", &trace)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout).into_owned()
                + &String::from_utf8_lossy(&output.stderr);
            let called = std::fs::read_to_string(&trace).unwrap_or_default();
            let mut called: Vec<_> = called.lines().collect();
            called.sort_unstable();
            called.dedup();
            let right = format!("{n} commands ({n} passed, 0 failed)");
            if !text.contains(&right) || with_ours != (called == *functions) {
                failures.push(format!("{script}, ours: {with_ours}, {called:?}\n{text}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
#[ignore = "needs $LIBACL_TESTS and perl"]
fn tools() {
    run(AS_USER);
}

#[test]
#[ignore = "needs $LIBACL_TESTS, perl, and root"]
fn tools_as_root() {
    assert!(nix::unistd::geteuid().is_root(), "not root");
    run(AS_ROOT);
}
