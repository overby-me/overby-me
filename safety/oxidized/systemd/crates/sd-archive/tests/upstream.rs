//! libarchive's own tests, unchanged. `$LIBARCHIVE_PROGRAMS` is what `unit-tests/small-libraries.nix` builds: the program with all of them, and the library.
//! `examples/archive_beside.rs` is loaded before that, does the same as the library, and compares. So a test applies if ours has read or written an archive
//! in it, or an ACL, and passes if there is no difference either.

use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

struct Setup {
    program: PathBuf,
    files: PathBuf,
    locales: PathBuf,
    ours: PathBuf,
    root: PathBuf,
}

struct Run {
    code: Option<i32>,
    output: String,
    /// What ours has done, and how often.
    trace: BTreeMap<String, usize>,
}

/// Some of the input is made to take all the memory that there is.
const MEMORY: &str = "--as=6000000000";

/// If the test has not found something that it needs, for all of it or for a part, and the rest is right
const SKIPPED: Option<i32> = Some(2);

/// Root's tests become this one after the program has started, too late for files of ours.
const NOBODY: u32 = 65534;

fn is_root() -> bool {
    // SAFETY: only a number.
    unsafe { libc::geteuid() == 0 }
}

fn make_directory(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    if is_root() {
        std::os::unix::fs::chown(path, Some(NOBODY), Some(NOBODY)).unwrap();
    }
}

impl Setup {
    fn new(name: &str) -> Self {
        let tests =
            std::env::var_os("LIBARCHIVE_PROGRAMS").expect("$LIBARCHIVE_PROGRAMS is not set");
        let tests = Path::new(&tests);
        let exe = std::env::current_exe().unwrap();
        let ours = exe
            .ancestors()
            .map(|d| d.join("examples/libarchive_beside.so"));
        let ours = ours.into_iter().find(|p| p.exists());
        let root = std::env::temp_dir().join(format!("libarchive-{name}-{}", std::process::id()));
        make_directory(&root);
        Self {
            program: tests.join("bin/libarchive_test"),
            files: tests.join("files"),
            locales: tests.join("locale/locale-archive"),
            ours: ours.expect("the example archive_beside is not there, build it first"),
            root,
        }
    }

    /// There may be another one in the variable.
    fn library(&self) -> PathBuf {
        self.files.with_file_name("lib")
    }

    /// The program lists them if it does not understand its options.
    fn tests(&self) -> Vec<String> {
        let mut command = Command::new(&self.program);
        command.env("LD_LIBRARY_PATH", self.library());
        let output = command.arg("-l").output().unwrap();
        let text = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
        let name = |line: &str| Some(line.trim().split_once(": ")?.1.to_owned());
        let list = text.lines().filter(|l| l.contains(": test_"));
        let list: Vec<_> = list.filter_map(name).collect();
        assert!(!list.is_empty(), "{text}");
        list
    }

    fn run(&self, test: &str, ours: bool) -> Run {
        let directory = self.root.join(test);
        make_directory(&directory);
        let trace = directory.join("trace");
        let mut command = Command::new("prlimit");
        command
            .args([MEMORY, "timeout", "120"])
            .arg(&self.program)
            .args(["-s", "-v", "-r"])
            .arg(&self.files)
            .arg(test)
            .env("LD_LIBRARY_PATH", self.library())
            .env("TMPDIR", &directory)
            .env_remove("LOCPATH")
            .env_remove("LOCALE_ARCHIVE_2_27")
            .env("LOCALE_ARCHIVE", &self.locales);
        if is_root() {
            command.uid(NOBODY).gid(NOBODY);
        }
        if ours {
            command
                .env("LD_PRELOAD", &self.ours)
                .env("ARCHIVE_BESIDE_TRACE", &trace);
        }
        let output = command.output().unwrap();
        let text = [output.stdout, output.stderr].concat();
        let mut counts = BTreeMap::new();
        for line in std::fs::read_to_string(&trace).unwrap_or_default().lines() {
            *counts.entry(line.to_owned()).or_default() += 1;
        }
        let _ = std::fs::remove_dir_all(directory);
        Run {
            code: output.status.code(),
            output: String::from_utf8_lossy(&text).into_owned(),
            trace: counts,
        }
    }

    /// All of them, some at the same time
    fn all(&self, ours: bool) -> BTreeMap<String, Run> {
        let left = Mutex::new(self.tests());
        let done = Mutex::new(BTreeMap::new());
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    loop {
                        let Some(test) = left.lock().unwrap().pop() else {
                            return;
                        };
                        let run = self.run(&test, ours);
                        done.lock().unwrap().insert(test, run);
                    }
                });
            }
        });
        done.into_inner().unwrap()
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
#[ignore = "needs $LIBARCHIVE_PROGRAMS"]
fn beside_the_library() {
    let s = Setup::new("beside");
    let mut sums = BTreeMap::<String, usize>::new();
    let (mut apply, mut skipped, mut wrong) = (Vec::new(), 0, Vec::new());
    let results = s.all(true);
    let n = results.len();
    for (test, run) in results {
        // That both refuse something is compared, but says little about the test. So does an archive whose entries have what ours does not write.
        let applies = |what: &String| !what.starts_with("not ours") && what != "refuse";
        let is_different = |what: &&String| what.starts_with("difference");
        let differences: Vec<_> = run.trace.keys().filter(is_different).collect();
        if run.trace.keys().any(applies) {
            apply.push(test.clone());
        } else {
            skipped += usize::from(run.code == SKIPPED);
        }
        let is_good = matches!(run.code, Some(0) | SKIPPED);
        if !is_good || !differences.is_empty() {
            let alone = s.run(&test, false).code;
            if run.trace.is_empty() && alone == run.code {
                println!("{test} fails with the library as well, and never asks ours");
                continue;
            }
            wrong.push(format!(
                "{test}: {:?}, {alone:?} without ours, {differences:?}\n{}",
                run.code, run.output
            ));
        }
        for (what, count) in run.trace {
            *sums.entry(what).or_default() += count;
        }
    }
    println!(
        "{n} tests, {} apply, {} wrong, {skipped} of the others miss something\n{apply:?}",
        apply.len(),
        wrong.len()
    );
    println!("{sums:#?}");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Two of them compress with that program.
    let lz4 = Command::new("lz4").arg("--version").output().is_ok();
    assert_eq!([n, apply.len()], [936, if lz4 { 176 } else { 174 }]);
}
