//! Whatever goes wrong in a target is noticed, and the input is in a file afterwards.

use fuzz_harness::{MemFile, Target, text};
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Output};

const KIND: &str = "FUZZ_HARNESS_TEST";
const BAD: &[u8] = b"bad input";

/// Does nothing but in the processes that `run()` starts, one for each kind of failure.
#[test]
fn target() {
    let Ok(kind) = std::env::var(KIND) else {
        return;
    };
    let target = Target::without_corpus("fuzz-self")
        .seeds([&b"good"[..], BAD])
        .memory(1 << 20)
        .seconds(1);
    target.run(|data| {
        if kind == "leak" {
            Box::leak(vec![1u8; (600 << 10) + data.len()].into_boxed_slice());
        }
        if data != BAD {
            return;
        }
        match kind.as_str() {
            "panic" => assert_eq!(data.len(), 0, "not empty"),
            "overflow" => {
                let _ = data[0] - 200;
            }
            "abort" => std::process::abort(),
            "exit" => std::process::exit(0),
            "memory" => drop(vec![1u8; 2 << 20]),
            "endless" => std::thread::sleep(std::time::Duration::from_secs(60)),
            "stack" => assert_ne!(deep(1), 0),
            _ => {}
        }
    });
}

#[expect(unconditional_recursion, reason = "it has to use up the stack")]
fn deep(n: u64) -> u64 {
    std::hint::black_box([n; 64])[0] + deep(n + 1)
}

fn run(kind: &str, rounds: u64) -> (Output, String) {
    let dir = std::env::temp_dir().join(format!("fuzz-self-{kind}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "target", "--nocapture"])
        .env(KIND, kind)
        .env("FUZZ_OUTPUT", &dir)
        .env("FUZZ_ROUNDS", rounds.to_string())
        .env_remove("FUZZ_QUEUE")
        .env_remove("FUZZ_INPUT")
        .env_remove("FUZZ_SEED")
        .output()
        .unwrap();
    for file in std::fs::read_dir(&dir).unwrap() {
        assert_eq!(std::fs::read(file.unwrap().path()).unwrap(), BAD);
    }
    let n = std::fs::read_dir(&dir).unwrap().count();
    assert_eq!(n, usize::from(kind != "none"), "{kind}");
    std::fs::remove_dir_all(dir).unwrap();
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    (output, said)
}

#[test]
fn failures_are_noticed() {
    for (kind, expected) in [
        ("panic", "not empty"),
        ("overflow", "attempt to subtract with overflow"),
        ("abort", "aborted"),
        ("exit", "called exit()"),
        ("memory", "takes too much memory"),
        ("endless", "does not end"),
        ("stack", "crashed with SIG"),
        ("leak", "keeps memory: "),
    ] {
        let (output, said) = run(kind, 0);
        assert!(said.contains(expected), "{kind}: {said}");
        assert!(said.contains("FUZZ_INPUT="), "{kind}: {said}");
        // Exiting is the one that would have looked like a success.
        assert!(
            !output.status.success() || kind == "exit",
            "{kind}: {:?}",
            output.status.signal()
        );
    }
}

#[test]
fn the_same_seed_makes_the_same_input() {
    let (output, said) = run("none", 500);
    assert!(output.status.success(), "{said}");

    let inputs = |target: Target| {
        let mut inputs = Vec::new();
        target.run(|data| inputs.push(data.to_vec()));
        inputs
    };
    let target = || {
        Target::without_corpus("fuzz-same")
            .seeds(["key=1\n[Section]\n"])
            .max_len(100)
    };
    let first = inputs(target());
    assert_eq!(first, inputs(target()));
    assert!(first.iter().skip(1).all(|data| data.len() <= 100));
    // Not all of it is the same or empty.
    let different: std::collections::BTreeSet<_> = first.iter().collect();
    assert!(different.len() > first.len() / 2);
}

#[test]
fn helpers() {
    assert_eq!(text(b"a\xffb\0c"), "a\u{fffd}b");
    assert_eq!(std::fs::read(MemFile::new(b"abc").path()).unwrap(), b"abc");
}
