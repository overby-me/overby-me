//! Upstream's own tests for ukify, `src/ukify/test/test_ukify.py`, unchanged, with our program: `upstream/ukify.py` takes the place of the
//! module that they import.
//!
//! `UKIFY_TESTS=.../src/ukify/test cargo test -p ukify --test upstream -- --ignored --nocapture`. They want pytest, pefile, cryptography and
//! Pillow for Python, openssl, sbsign, sbverify, pesign, efikeygen, certutil, objcopy and objdump, a kernel in /lib/modules, and
//! `$EFI_ADDON`, the stub for addons.

use std::path::Path;
use std::process::{Command, Stdio};

/// `test_shell_join`, `test_round_up` and `test_apply_config`, whose vectors are in unit tests
const INTERNAL: usize = 3;

#[test]
#[ignore = "needs $UKIFY_TESTS"]
fn test_ukify() {
    let tests = std::env::var("UKIFY_TESTS").unwrap();
    let shim = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/upstream");
    let output = Command::new("python3")
        .args(["-m", "pytest", "-p", "no:cacheprovider", "-rs", "-v"])
        .arg(format!("{tests}/test_ukify.py"))
        .env("PYTHONPATH", shim)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("UKIFY", env!("CARGO_BIN_EXE_ukify"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    println!("{text}{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{}", output.status);

    let count = |what: &str| text.lines().filter(|l| l.contains(what)).count();
    let skipped = count("::test_") - count(" PASSED");
    let internal = text
        .lines()
        .filter(|l| l.starts_with("SKIPPED") && l.contains("no command line shows this"))
        .count();
    assert_eq!((skipped, internal), (INTERNAL, INTERNAL), "skipped");
}
