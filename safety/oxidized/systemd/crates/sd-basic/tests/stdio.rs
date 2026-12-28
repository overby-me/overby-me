#[macro_use(eprint, eprintln, print, println)]
extern crate sd_basic;

use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus, Output};

const CHILD: &str = "TEST_STDIO_CHILD";

/// Not a test of its own: the process that the others start.
#[test]
fn child() {
    let Ok(mode) = std::env::var(CHILD) else {
        return;
    };
    if mode == "sigpipe" {
        sd_basic::signal_util::restore_inherited_sigpipe();
        // SAFETY: this affects nothing but the process.
        unsafe { libc::raise(libc::SIGPIPE) };
        std::process::exit(43);
    }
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

fn status_after_sigpipe(inherited: libc::sighandler_t) -> ExitStatus {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["child", "--exact", "--test-threads=1"]);
    c.env(CHILD, "sigpipe");
    // SAFETY: signal() may be called between fork and exec.
    unsafe {
        c.pre_exec(move || {
            libc::signal(libc::SIGPIPE, inherited);
            Ok(())
        });
    }
    c.output().unwrap().status
}

#[test]
fn a_closed_pipe_does_what_was_inherited() {
    assert_eq!(status_after_sigpipe(libc::SIG_IGN).code(), Some(43));
    assert_eq!(
        status_after_sigpipe(libc::SIG_DFL).signal(),
        Some(libc::SIGPIPE)
    );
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
