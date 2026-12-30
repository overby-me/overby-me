//! util-linux' own tests: scripts that compare what its programs print with what is expected. `$UTIL_LINUX_TESTS` is what `unit-tests/util-linux.nix`
//! builds of them.
//!
//! Each script runs three times: without ours, so that a program ends as soon as it needs it, with the libraries of util-linux, and with ours in their
//! place. A case counts if it fails without ours and passes with it. One that does not apply is in a list, with the reason, and has to pass without ours,
//! or to fail with it: this way the list hides no pass, and nobody takes a case that never came to ours for one. If all cases of a script pass without
//! ours, there is no need for the other two.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};

use sd_basic::virt::{Virtualization, detect_vm};

/// What is different from a run with the libraries of util-linux
#[derive(Default)]
pub struct Variant {
    /// The name that programs load, and the file
    pub libraries: Vec<(&'static str, PathBuf)>,
    pub environment: Vec<(&'static str, OsString)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Passed,
    Failed,
    Skipped,
}

/// The outcome of each case, and what the scripts have printed until then
type Outcomes = BTreeMap<String, (Outcome, String)>;

pub fn tests() -> PathBuf {
    std::env::var_os("UTIL_LINUX_TESTS")
        .expect("$UTIL_LINUX_TESTS is not set")
        .into()
}

/// An example of a crate, which cargo has put near this program
pub fn interface(name: &str) -> PathBuf {
    let file = format!("examples/lib{name}.so");
    let exe = std::env::current_exe().unwrap();
    let path = exe.ancestors().map(|d| d.join(&file)).find(|p| p.exists());
    path.unwrap_or_else(|| panic!("{file} is not there, build it first"))
}

/// `NAME: DESCRIPTION: [NUMBER] CASE ... OUTCOME`, or without the brackets if a script is a single case
fn parse(script: &str, line: &str) -> Option<(String, Outcome)> {
    let (head, outcome) = line.split_once(" ...")?;
    let outcome = outcome.trim_start();
    let kinds = [
        ("OK", Outcome::Passed),
        ("SKIPPED", Outcome::Skipped),
        ("FAILED", Outcome::Failed),
        ("KNOWN FAILED", Outcome::Failed),
    ];
    let (_, outcome_kind) = kinds.into_iter().find(|(s, _)| outcome.starts_with(s))?;
    match head.split_once(": [") {
        Some((_, case)) => {
            let case = case.split_once("] ")?.1.trim_end();
            Some((format!("{script}-{case}"), outcome_kind))
        }
        // The sum of a script with several
        None if outcome.contains("sub-tests") => None,
        None => Some((script.to_owned(), outcome_kind)),
    }
}

/// The directory in which util-linux is said to be built, with the programs and one variant of the libraries
struct Build<'a> {
    root: PathBuf,
    variant: &'a Variant,
}

impl<'a> Build<'a> {
    fn new(name: &str, variant: &'a Variant) -> Self {
        let tests = tests();
        let name = format!("util-linux-tests-{}-{name}", std::process::id());
        let root = std::env::temp_dir().join(name);
        std::fs::create_dir_all(root.join("libs")).unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        // The programs find their libraries beside themselves, so these are no links.
        for file in tests.join("bin").read_dir().unwrap() {
            let file = file.unwrap();
            std::fs::copy(file.path(), root.join(file.file_name())).unwrap();
        }
        std::fs::copy(tests.join("src/config.h"), root.join("config.h")).unwrap();
        for file in tests.join("lib").read_dir().unwrap() {
            let file = file.unwrap();
            let link = root.join("libs").join(file.file_name());
            std::os::unix::fs::symlink(file.path(), link).unwrap();
        }
        for (name, file) in &variant.libraries {
            let link = root.join("libs").join(name);
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(file, link).unwrap();
        }
        Self { root, variant }
    }

    fn run(&self, script: &str) -> Outcomes {
        let source = tests().join("src");
        let environment = self.variant.environment.iter();
        let output = Command::new("timeout")
            .args(["600", "bash", "-c", "exec 2>&1; exec bash \"$@\"", "bash"])
            .arg(source.join("tests/ts").join(script))
            .arg(format!("--srcdir={}", source.display()))
            .arg(format!("--builddir={}", self.root.display()))
            .args(["--parsable", "--show-diff"])
            .envs(environment.map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&output.stdout);
        let mut outcomes = Outcomes::new();
        let mut log = String::new();
        for line in output.lines() {
            let _ = writeln!(log, "{line}");
            if let Some((case, outcome)) = parse(script, line) {
                outcomes.insert(case, (outcome, std::mem::take(&mut log)));
            }
        }
        assert!(!outcomes.is_empty(), "{script} has no result:\n{output}");
        outcomes
    }
}

impl Drop for Build<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Some scripts want root, and load modules or make devices.
pub fn assert_vm() {
    assert!(nix::unistd::geteuid().is_root(), "this wants root");
    assert_ne!(
        detect_vm(),
        Ok(Virtualization::None),
        "only in a virtual machine"
    );
}

/// `absent` are the reasons why cases do not apply, where `NAME*` stands for all that begin with it. `expected` is how many cases there are, and how
/// many apply.
pub fn check(
    what: &str,
    scripts: &[&str],
    ours: &Variant,
    without: &Variant,
    absent: &[(&str, &[&str])],
    expected: [usize; 2],
) {
    /// The scripts use the same devices.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);

    let none = Variant::default();
    let [build_without, build_theirs, build_ours] =
        [("without", without), ("theirs", &none), ("ours", ours)]
            .map(|(name, variant)| Build::new(name, variant));
    let [mut without, mut theirs, mut ours] = [const { Outcomes::new() }; 3];
    for script in scripts {
        let mut outcomes = build_without.run(script);
        if outcomes.values().any(|(o, _)| *o != Outcome::Passed) {
            theirs.append(&mut build_theirs.run(script));
            ours.append(&mut build_ours.run(script));
        } else {
            theirs.append(&mut outcomes.clone());
        }
        without.append(&mut outcomes);
    }
    let outcome = |of: &Outcomes, case: &str| of.get(case).map(|(outcome, _)| *outcome);
    let is_match = |pattern: &str, case: &str| match pattern.strip_suffix('*') {
        Some(start) => case.starts_with(start),
        None => pattern == case,
    };
    let reason = |case: &str| {
        let mut lists = absent.iter();
        lists.find(|(_, cases)| cases.iter().any(|p| is_match(p, case)))
    };
    let mut wrong = Vec::new();
    let mut apply = 0;
    let mut sums: BTreeMap<&str, usize> = BTreeMap::new();
    for (case, (with_theirs, log)) in &theirs {
        let (with_ours, with_none) = (outcome(&ours, case), outcome(&without, case));
        let is_passed = |o| o == Some(Outcome::Passed);
        let counts = is_passed(with_ours) && !is_passed(with_none);
        if let Some((reason, _)) = reason(case) {
            *sums.entry(*reason).or_default() += 1;
            if counts {
                wrong.push(format!("{case} applies, although it is in the list"));
            }
            continue;
        }
        apply += 1;
        if *with_theirs != Outcome::Passed {
            wrong.push(format!(
                "{case} is {with_theirs:?} with the library of util-linux:\n{log}"
            ));
        } else if !counts {
            let log = ours.get(case).map_or("", |(_, log)| log);
            wrong.push(format!(
                "{case} is {with_ours:?}, and {with_none:?} without ours:\n{log}"
            ));
        }
    }
    let known: Vec<&str> = absent
        .iter()
        .flat_map(|(_, cases)| cases.iter().copied())
        .collect();
    for pattern in known {
        if !theirs.keys().any(|case| is_match(pattern, case)) {
            wrong.push(format!("there is no {pattern}"));
        }
    }
    println!("{what}: {} cases, {apply} apply", theirs.len());
    for (reason, n) in sums {
        println!("  {n}: {reason}");
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(
        [theirs.len(), apply],
        expected,
        "{what}: how many there are, and how many apply"
    );
}
