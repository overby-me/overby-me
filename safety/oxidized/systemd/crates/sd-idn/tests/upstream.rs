//! libidn2's own tests, unchanged: `$LIBIDN2_TESTS` is what `unit-tests/small-libraries.nix` builds, the programs and the library. Nobody reads their sources.
//! `examples/idn_in_place.rs` is loaded before the library, and answers what ours can.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The programs in which ours was asked, and how often.
const OURS: &[(&str, usize)] = &[
    ("test-IdnaTest-inc", 47),
    ("test-IdnaTest-txt", 12_132),
    ("test-glibc", 38),
    ("test-locale", 2),
    ("test-lookup", 4_448_672),
    ("test-register", 22),
    ("test-strerror", 15),
    ("test-tounicode", 251),
];

/// Punycode with functions that the manual does not have, and the version of the library.
const OTHERS: &[&str] = &["test-compat-punycode", "test-punycode", "test-version"];

/// Nothing here needs as much.
const MEMORY: &str = "--as=6000000000";

fn example() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let paths = exe
        .ancestors()
        .map(|d| d.join("examples/libidn_in_place.so"));
    let path = paths.into_iter().find(|p| p.exists());
    path.expect("the example idn_in_place is not there, build it first")
}

fn run(tests: &Path, program: &str, ours: Option<&Path>) -> (Output, usize) {
    let trace = std::env::temp_dir().join(format!("libidn2-{program}-{}", std::process::id()));
    let mut command = Command::new("prlimit");
    command
        .args([MEMORY, "timeout", "300"])
        .arg(tests.join("tests").join(program))
        // Where the names of Unicode are.
        .current_dir(tests.join("tests"))
        .env("LC_ALL", "C.UTF-8")
        .env("LD_LIBRARY_PATH", tests.join("lib"));
    if let Some(ours) = ours {
        command
            .env("LD_PRELOAD", ours)
            .env("IDN_IN_PLACE_TRACE", &trace);
    }
    let output = command.output().unwrap();
    let text = std::fs::read_to_string(&trace).unwrap_or_default();
    let _ = std::fs::remove_file(trace);
    let counts = text.lines().filter_map(|l| l.split_once(" ours "));
    (
        output,
        counts.map(|(n, _)| n.parse::<usize>().unwrap()).sum(),
    )
}

/// What `test-lookup` says about the names that went wrong.
fn wrong_names(output: &Output) -> Vec<String> {
    let text = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<_> = text.lines().collect();
    let wrong = lines.windows(2).filter(|l| l[1].starts_with("expected rc"));
    wrong.map(|l| l.join(": ")).collect()
}

#[test]
#[ignore = "needs $LIBIDN2_TESTS"]
fn programs() {
    let tests = std::env::var_os("LIBIDN2_TESTS").expect("$LIBIDN2_TESTS is not set");
    let tests = Path::new(&tests);
    let ours = example();
    let mut counts = BTreeMap::new();
    for entry in std::fs::read_dir(tests.join("tests")).unwrap() {
        let program = entry.unwrap().file_name().into_string().unwrap();
        if !program.starts_with("test-") {
            continue;
        }
        let (original, n) = run(tests, &program, None);
        assert!(
            original.status.success() && n == 0,
            "{program} fails with libidn2: {original:?}"
        );
        let (output, n) = run(tests, &program, Some(&ours));
        println!("{program}: ours was asked {n} times");
        if program == "test-lookup" {
            // UTS #46 of Unicode 17 ignores this character. libidn2 2.3.8 has older tables, where it is not allowed.
            let wrong = wrong_names(&output);
            println!("{wrong:#?}");
            assert_eq!(wrong.len(), 2);
            assert!(wrong.iter().all(|name| name.contains('\u{206a}')));
        } else {
            assert!(output.status.success(), "{program}: {output:?}");
        }
        counts.insert(program, n);
    }
    let others = OTHERS.iter().map(|p| (*p, 0));
    let expected = OURS.iter().copied().chain(others);
    let expected: BTreeMap<_, _> = expected.map(|(p, n)| (p.to_owned(), n)).collect();
    assert_eq!(counts, expected);
}
