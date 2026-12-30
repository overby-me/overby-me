//! Linux-PAM's own tests, once with its library and once with ours, `examples/pam_for_tests.rs`. The modules are always its own.
//!
//! There are three kinds: programs that call the functions of the library, a program that loads a module, for each module, and programs that
//! write a file for `pam.d`, start a transaction, and compare what the six functions return. Two of these six are left out with
//! `$TESTS_LEAVE_OUT`, since systemd does not call them.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Of 82 in Linux-PAM 1.7.3. The rest is for two modules that want libselinux, which nixpkgs builds without, and `tst-dlopen` without a module
/// is none.
const ALL: usize = 78;
const LEFT_OUT: &str = "pam_authenticate pam_chauthtok";
const DO_NOT_APPLY: [(&str, &str); 11] = [
    ("tst-pam_authenticate", "not a function of ours"),
    ("tst-pam_chauthtok", "not a function of ours"),
    ("tst-pam_mkargv", "a function inside of libpam"),
    // These two are written anew in `src/tests/linux_pam.rs`.
    ("tst-pam_get_data", "writes into libpam's handle"),
    ("tst-pam_set_data", "writes into libpam's handle"),
    ("dlopen pam_loginuid", "under the GPL, not looked at"),
    ("dlopen pam_keyinit", "under the GPL, not looked at"),
    // With libpam they fail as well then.
    (
        "tst-pam_canonicalize_user-retval",
        "needs pam_authenticate()",
    ),
    ("tst-pam_faillock-retval", "needs pam_authenticate()"),
    ("tst-pam_listfile-retval", "needs pam_authenticate()"),
    ("tst-pam_rootok-retval", "needs pam_authenticate()"),
];

struct Test {
    name: String,
    program: PathBuf,
    /// The module to load
    argument: Option<PathBuf>,
    directory: PathBuf,
}

fn names(directory: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(directory).unwrap();
    let mut names: Vec<_> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// All of them, each with a directory below `work` that has the modules where it looks for them.
fn tests(package: &Path, work: &Path) -> Vec<Test> {
    let mut tests = Vec::new();
    for name in names(&package.join("tests")) {
        if name.starts_with("tst-pam_") {
            tests.push(Test {
                program: package.join("tests").join(&name),
                argument: None,
                directory: work.to_owned(),
                name,
            });
        }
    }
    let modules = package.join("modules");
    for module in names(&modules) {
        let directory = work.join(&module);
        std::fs::create_dir(&directory).unwrap();
        let file = modules.join(&module).join(format!("{module}.so"));
        symlink(&file, directory.join(format!("{module}.so"))).unwrap();
        tests.push(Test {
            name: format!("dlopen {module}"),
            program: package.join("tests/tst-dlopen"),
            argument: Some(file),
            directory: directory.clone(),
        });
        let name = format!("tst-{module}-retval");
        let program = modules.join(&module).join(&name);
        if program.exists() {
            tests.push(Test {
                name,
                program,
                argument: None,
                directory,
            });
        }
    }
    tests
}

impl Test {
    /// What it says if it fails, and all that it says.
    fn run(&self, package: &Path, library: (&str, &Path)) -> (Result<(), String>, String) {
        let output = Command::new(&self.program)
            .args(&self.argument)
            .current_dir(&self.directory)
            .env_remove("LD_LIBRARY_PATH")
            .env("srcdir", package.join("tests"))
            .env("TESTS_LEAVE_OUT", LEFT_OUT)
            .env(library.0, library.1)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stderr).into_owned();
        let result = match output.status.success() {
            true => Ok(()),
            false => Err(format!("{}: {}\n{text}", self.name, output.status)),
        };
        (result, text)
    }
}

#[test]
#[ignore = "needs $LINUX_PAM_TESTS"]
fn tests_of_linux_pam() {
    let package = PathBuf::from(std::env::var_os("LINUX_PAM_TESTS").expect("$LINUX_PAM_TESTS"));
    let ours = std::env::current_exe()
        .unwrap()
        .ancestors()
        .map(|d| d.join("examples/libpam_for_tests.so"))
        .find(|p| p.exists())
        .expect("build the examples first");
    let work = std::env::temp_dir().join(format!("linux-pam-{}", std::process::id()));
    std::fs::create_dir(&work).unwrap();
    let tests = tests(&package, &work);
    assert_eq!(tests.len(), ALL);
    let (mut passed, mut failed) = (0, Vec::new());
    for test in &tests {
        if let Some((_, why)) = DO_NOT_APPLY.iter().find(|(n, _)| *n == test.name) {
            println!("{} does not apply: {why}", test.name);
            continue;
        }
        let c = ("LD_LIBRARY_PATH", &*package.join("libpam"));
        let (result, _) = test.run(&package, c);
        result.expect("it fails with libpam as well");
        let (result, text) = test.run(&package, ("LD_PRELOAD", &ours));
        // The dynamic linker complains, as ours has no versions of symbols. So we know that it was ours.
        let was_ours = text.contains("libpam_for_tests.so: no version information available");
        assert!(was_ours || text.is_empty(), "{}: {text}", test.name);
        match result {
            Ok(()) => passed += 1,
            Err(e) => failed.push(e),
        }
    }
    std::fs::remove_dir_all(&work).unwrap();
    println!("{passed} of {ALL} tests pass");
    assert!(failed.is_empty(), "{failed:#?}");
    assert_eq!(passed, ALL - DO_NOT_APPLY.len());
}
