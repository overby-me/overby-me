#[macro_use(eprint, eprintln, print, println)]
extern crate sd_basic;

use std::os::fd::AsRawFd;
use std::process::{Command, Output};

const CHILD: &str = "TEST_STDIO_CHILD";

/// Not a test of its own: the process that the others start.
#[test]
fn child() {
    let Ok(mode) = std::env::var(CHILD) else {
        return;
    };
    if mode == "full" {
        // Not from the outside, since the test runner writes something first and does not survive that.
        let full = std::fs::File::options()
            .write(true)
            .open("/dev/full")
            .unwrap();
        for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            // SAFETY: Both are open, and nothing else runs in this process.
            assert_eq!(unsafe { libc::dup2(full.as_raw_fd(), fd) }, fd);
        }
    }
    let what = "to nobody";
    for _ in 0..3 {
        println!("{what}, {}", 1);
        println!();
        print!("{what}");
        eprintln!("{what}, {}", 2);
        eprintln!();
        eprint!("{what}");
    }
    std::process::exit(42);
}

fn run_child(mode: &str) -> Output {
    Command::new(std::env::current_exe().unwrap())
        .args(["child", "--exact", "--nocapture", "--test-threads=1", "-q"])
        .env(CHILD, mode)
        .output()
        .unwrap()
}

#[test]
fn output_that_fails_does_not_end_the_program() {
    assert_eq!(run_child("full").status.code(), Some(42));
}

#[test]
fn output_arrives_as_with_the_standard_library() {
    let output = run_child("normal");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.ends_with(&"to nobody, 1\n\nto nobody".repeat(3)),
        "{text:?}"
    );
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "to nobody, 2\n\nto nobody".repeat(3)
    );
}
