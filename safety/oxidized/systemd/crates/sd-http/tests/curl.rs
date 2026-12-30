//! curl's own tests with its own servers, run by its own script, with a program of ours in the place of `curl`:
//! `examples/curl_for_tests.rs`. Then those that apply run with `curl` itself.
//!
//! Each test is a file that says what the servers answer, how `curl` is called, and what it has to send, print and return. The script
//! wants perl, stunnel, nghttpx and openssl in `$PATH`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Of curl 8.23.0
const ALL: usize = 2138;
/// The others need something that systemd does not use of the library, or are not about it. Two of these depend on the system: one
/// has very many open files, one wants `ip6-localhost` in `/etc/hosts`.
const APPLY: usize = 362;
/// They only fail in the text of the error, after the right status. Our programs have the status only.
const OTHER_TEXT: [u32; 2] = [728, 2119];

#[derive(Default)]
struct Results {
    passed: BTreeSet<u32>,
    failed: BTreeMap<u32, String>,
    /// What this curl cannot do, or the script cannot do here, and for how many tests
    skipped: BTreeMap<String, usize>,
    /// Why our program has refused
    not_there: BTreeMap<u32, String>,
}

impl Results {
    fn read(&mut self, text: &str) {
        let mut current: Option<(u32, String)> = None;
        for line in text.lines() {
            let test = line.strip_prefix("test ").and_then(|l| l.split_once(" ["));
            if let Some(n) = test.and_then(|(n, _)| n.parse().ok()) {
                self.end(current.replace((n, String::new())));
            } else if line.starts_with("TESTDONE") {
                self.end(current.take());
            } else if let Some(line) = line.strip_prefix("TESTINFO: \"") {
                let (why, n) = line.split_once("\" ").unwrap();
                let n = n.split(' ').next().unwrap();
                self.skipped.insert(why.to_owned(), n.parse().unwrap());
            } else if let Some((_, text)) = &mut current {
                text.push_str(line);
                text.push('\n');
            }
        }
    }

    /// One that fails can be tried again.
    fn end(&mut self, test: Option<(u32, String)>) {
        match test {
            Some((n, text)) if text.contains("--- OK (") => {
                self.failed.remove(&n);
                self.passed.insert(n);
            }
            Some((n, text)) => {
                self.failed.insert(n, text);
            }
            None => {}
        }
    }
}

fn run(source: &Path, program: &Path, name: &str, tests: &[String]) -> Results {
    // Paths of sockets are short.
    let directory = std::env::temp_dir().join(format!("curl-{name}-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let copy = Command::new("cp")
        .args(["--recursive", "--no-preserve=ownership"])
        .args(["tests", "src", "lib"].map(|d| source.join(d)))
        .arg(&directory)
        .status();
    assert!(copy.unwrap().success());
    let writable = Command::new("chmod")
        .args(["--recursive", "u+w"])
        .arg(&directory)
        .status();
    assert!(writable.unwrap().success());

    let not_there = directory.join("not-there");
    let output = Command::new("perl")
        .args(["-I.", "./runtests.pl", "-a", "-n", "-j8", "-vc"])
        .arg(source.join("src/curl"))
        .arg("-c")
        .arg(program)
        .args(tests)
        .current_dir(directory.join("tests"))
        .env("CURL_NOT_THERE", &not_there)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let mut results = Results::default();
    results.read(&text);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(
        !(results.passed.is_empty() && results.failed.is_empty()),
        "{text}{errors}"
    );

    let refused = std::fs::read_to_string(not_there).unwrap_or_default();
    for line in refused.lines() {
        let (why, arguments) = line.split_once('\t').unwrap();
        // The script looks at the program before it begins.
        if let Some(trace) = arguments.split("/trace").nth(1) {
            let n = trace.split(' ').next().unwrap();
            results.not_there.insert(n.parse().unwrap(), why.into());
        }
    }
    std::fs::remove_dir_all(&directory).unwrap();
    results
}

/// Why a test is not about us, whatever became of it
fn other(source: &Path, n: u32, ours: &Results) -> Option<String> {
    // Some are not UTF-8.
    let file = std::fs::read(source.join(format!("tests/data/test{n}"))).unwrap();
    let file = String::from_utf8_lossy(&file);
    // Those for functions of the library or of the program have no command.
    if file.contains("<tool>") || !file.contains("<command") {
        Some("programs in C that use the library, and unit tests".into())
    } else if file.contains("<command type=") {
        Some("scripts that look at curl's sources".into())
    } else {
        ours.not_there.get(&n).map(|why| format!("no {why}"))
    }
}

#[test]
#[ignore = "needs $CURL_TESTS, and perl, stunnel, nghttpx and openssl"]
fn tests_of_curl() {
    let source = PathBuf::from(std::env::var_os("CURL_TESTS").expect("$CURL_TESTS"));
    let program = std::env::current_exe()
        .unwrap()
        .ancestors()
        .map(|d| d.join("examples/curl_for_tests"))
        .find(|p| p.exists())
        .expect("build the examples first");
    let all = ["1", "to", "9999"].map(str::to_owned);
    let mut ours = run(&source, &program, "ours", &all);

    let mut others = ours.skipped.clone();
    let mut apply = Vec::new();
    for n in ours.passed.iter().chain(ours.failed.keys()) {
        match other(&source, *n, &ours) {
            Some(why) => *others.entry(why).or_default() += 1,
            None => apply.push(*n),
        }
    }
    ours.failed.retain(|n, text| {
        apply.contains(n) && !(OTHER_TEXT.contains(n) && text.contains("stderr FAILED"))
    });
    if !ours.failed.is_empty() {
        // Some look at the clock, so they get another chance when hardly anybody else runs.
        let again: Vec<_> = ours.failed.keys().map(u32::to_string).collect();
        ours.failed = run(&source, &program, "again", &again).failed;
    }

    println!(
        "{} of {ALL} tests apply, {} fail",
        apply.len(),
        ours.failed.len()
    );
    let mut others: Vec<_> = others.into_iter().collect();
    others.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    for (why, n) in &others {
        println!("{n:5} {why}");
    }
    assert!(ours.failed.is_empty(), "{:#?}", ours.failed);
    let others: usize = others.iter().map(|(_, n)| n).sum();
    assert_eq!((apply.len(), apply.len() + others), (APPLY, ALL));

    let numbers: Vec<_> = apply.iter().map(u32::to_string).collect();
    let theirs = run(&source, &source.join("src/curl"), "c", &numbers);
    assert!(theirs.failed.is_empty(), "{:#?}", theirs.failed);
    assert_eq!(theirs.passed.len(), apply.len());
}
