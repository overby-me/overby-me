//! cracklib's own tests: `$CRACKLIB_TESTS` is what `unit-tests/small-libraries.nix` builds, the programs, two dictionaries of the same words, and the words.
//! Nobody reads the sources. Its `make check` runs two scripts, whose commands it prints. Here they are again, with `examples/crack_in_place.rs` before the
//! library, and so is its list of bad passwords. libpwquality has no tests.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Nothing here needs as much.
const MEMORY: &str = "--as=6000000000";

fn example() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let paths = exe
        .ancestors()
        .map(|d| d.join("examples/libcrack_in_place.so"));
    let path = paths.into_iter().find(|p| p.exists());
    path.expect("the example crack_in_place is not there, build it first")
}

struct Setup {
    tests: PathBuf,
    ours: PathBuf,
    root: PathBuf,
}

impl Setup {
    fn new(name: &str) -> Self {
        let tests = std::env::var_os("CRACKLIB_TESTS").expect("$CRACKLIB_TESTS is not set");
        let root = std::env::temp_dir().join(format!("cracklib-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        Self {
            tests: Path::new(&tests).join("tests"),
            ours: example(),
            root,
        }
    }

    /// What a program says about these lines and a dictionary. With ours, it has to have called this function.
    fn run(&self, program: &str, dictionary: &str, input: &Path, ours: Option<&str>) -> String {
        let trace = self.root.join("trace");
        let mut command = Command::new("prlimit");
        command
            .args([MEMORY, "timeout", "300"])
            .arg(self.tests.join(program))
            .arg(self.tests.join(dictionary))
            .env("LD_LIBRARY_PATH", self.tests.with_file_name("lib"))
            .stdin(File::open(input).unwrap());
        if ours.is_some() {
            command
                .env("LD_PRELOAD", &self.ours)
                .env("CRACK_IN_PLACE_TRACE", &trace);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{program}: {output:?}");
        if let Some(function) = ours {
            assert_eq!(std::fs::read_to_string(&trace).unwrap().trim(), function);
            std::fs::remove_file(trace).unwrap();
        }
        String::from_utf8(output.stdout).unwrap()
    }

    /// The same from both, if `function` is ours or not.
    fn both(&self, program: &str, dictionary: &str, input: &Path, function: &str) -> String {
        let theirs = self.run(program, dictionary, input, None);
        let ours = self.run(program, dictionary, input, Some(function));
        for (ours, theirs) in ours.lines().zip(theirs.lines()) {
            assert_eq!(ours, theirs, "{program} {dictionary}");
        }
        assert_eq!(ours.lines().count(), theirs.lines().count());
        ours
    }

    fn input(&self, text: &str) -> PathBuf {
        let path = self.root.join("input");
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Both scripts, but the first one with all words instead of the one with number 50000.
#[test]
#[ignore = "needs $CRACKLIB_TESTS"]
fn scripts() {
    let s = Setup::new("scripts");
    let words = s.tests.join("words");
    let count = std::fs::read_to_string(&words).unwrap().lines().count();
    let numbers: String = (0..count).map(|n| format!("{n}\n")).collect();
    let numbers = s.input(&numbers);
    // both-endian.sh
    let other_order = s.both("testnum", "baddict", &numbers, "GetPW");
    assert_eq!(
        other_order,
        s.both("testnum", "testdict", &numbers, "GetPW")
    );
    assert!(other_order.contains("(word 50000) '"), "{other_order}");
    // checkdict.sh
    let checked = s.both("testlib", "testdict", &words, "FascistCheck");
    assert!(!checked.contains(": ok"), "{checked}");
    println!(
        "{count} words, {} lines about them",
        checked.lines().count()
    );
}

#[test]
#[ignore = "needs $CRACKLIB_TESTS"]
fn data() {
    let s = Setup::new("data");
    let checked = s.both(
        "testlib",
        "testdict",
        &s.tests.join("test-data"),
        "FascistCheck",
    );
    println!("{checked}");
    let words = s.tests.join("words");
    for dictionary in ["testdict", "baddict"] {
        let found = s.both("teststr", dictionary, &words, "FindPW");
        assert!(!found.contains("NOT FOUND"), "{found}");
    }
}
