//! libxkbcommon's own tests, unchanged. `$LIBXKBCOMMON_TESTS` is what `unit-tests/small-libraries.nix` builds: the programs, and the library that they are
//! linked with. `examples/xkb_verdict.rs` is loaded before that, and answers what ours can.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The programs that ask for something that ours has, and how often: keymaps in the format that systemd uses, others that are compared with the library
/// in that one, components of rules, and lists of directories.
const OURS: &[(&str, [usize; 4])] = &[
    ("extensions-directories", [0, 2, 0, 2]),
    ("test-buffercomp", [59, 1198, 0, 0]),
    ("test-context", [0, 0, 0, 7]),
    ("test-filecomp", [0, 13, 0, 0]),
    ("test-keymap", [0, 17, 0, 0]),
    ("test-keyseq", [20, 27, 0, 0]),
    ("test-log", [0, 14, 0, 0]),
    ("test-merge-modes", [180, 0, 0, 0]),
    ("test-modifiers", [2, 11, 0, 0]),
    ("test-rules-file", [0, 0, 209, 0]),
    ("test-rules-file-includes", [0, 0, 8, 0]),
    ("test-rulescomp", [5, 19, 0, 0]),
    ("test-state", [8, 14, 0, 0]),
    ("test-stringcomp", [8, 35, 0, 0]),
];

/// Keysyms, Compose, and parts of the library that ours does not have or has in another way.
const OTHERS: &[&str] = &[
    "test-atom",
    "test-compose",
    "test-introspection",
    "test-keysym",
    "test-keysym-unicode",
    "test-messages",
    "test-utf8",
    "test-utils",
];

/// In the order of [`OURS`]
const TRACES: [&str; 4] = [
    "keymap",
    "keymap of the first format",
    "components",
    "includes",
];

/// Nothing here needs as much.
const MEMORY: &str = "--as=6000000000";

fn example() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let path = exe
        .ancestors()
        .map(|d| d.join("examples/libxkb_verdict.so"));
    let path = path.into_iter().find(|p| p.exists());
    path.expect("the example xkb_verdict is not there, build it first")
}

/// How often it has asked ours. Panics if it fails.
fn run(tests: &Path, program: &str, ours: Option<&Path>) -> [usize; 4] {
    let directory =
        std::env::temp_dir().join(format!("libxkbcommon-{program}-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let trace = directory.join("trace");
    let mut command = Command::new("prlimit");
    command
        .args([MEMORY, "timeout", "100"])
        .arg(tests.join("tests").join(program))
        .env("LD_LIBRARY_PATH", tests.join("lib"))
        .env("top_srcdir", tests)
        .env("top_builddir", tests)
        .env("TMPDIR", &directory);
    if let Some(ours) = ours {
        command
            .env("LD_PRELOAD", ours)
            .env("XKB_VERDICT_TRACE", &trace);
    }
    let output = command.output().unwrap();
    let text = std::fs::read_to_string(&trace).unwrap_or_default();
    std::fs::remove_dir_all(directory).unwrap();
    let who = if ours.is_some() {
        "ours"
    } else {
        "libxkbcommon"
    };
    assert!(
        output.status.success(),
        "{program} fails with {who}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    TRACES.map(|what| text.lines().filter(|l| *l == what).count())
}

#[test]
#[ignore = "needs $LIBXKBCOMMON_TESTS"]
fn programs() {
    let tests = std::env::var_os("LIBXKBCOMMON_TESTS").expect("$LIBXKBCOMMON_TESTS is not set");
    let tests = Path::new(&tests);
    let ours = example();
    let programs = std::fs::read_dir(tests.join("tests")).unwrap();
    let mut counts = BTreeMap::new();
    for program in programs {
        let program = program.unwrap().file_name().into_string().unwrap();
        assert_eq!(run(tests, &program, None), [0; 4]);
        let n = run(tests, &program, Some(&ours));
        println!("{program}: {n:?}");
        counts.insert(program, n);
    }
    let others = OTHERS.iter().map(|p| (*p, [0; 4]));
    let expected = OURS.iter().copied().chain(others);
    let expected: BTreeMap<_, _> = expected.map(|(p, n)| (p.to_owned(), n)).collect();
    assert_eq!(counts, expected);
}
