//! Starts a program again without this library.

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::{Mutex, Once};

const LOG: &str = "SD_LUKS_LOG";

/// What was read from the standard input, which cannot be read twice if it is a pipe
static INPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());

pub fn remember_input(data: &[u8]) {
    INPUT.lock().unwrap().extend_from_slice(data);
}

fn arguments() -> Vec<OsString> {
    let all = std::fs::read("/proc/self/cmdline").unwrap_or_default();
    let all = all.strip_suffix(b"\0").unwrap_or(&all).split(|b| *b == 0);
    all.map(|a| OsString::from_vec(a.to_vec())).collect()
}

fn write(log: &OsString, what: &str) {
    let arguments: Vec<String> = arguments()
        .iter()
        .map(|a| a.to_string_lossy().replace('\n', " "))
        .collect();
    let line = format!("{what}\t{}\n", arguments.join(" "));
    let log = File::options().append(true).create(true).open(log);
    let _ = log.and_then(|mut f| f.write_all(line.as_bytes()));
}

/// For each program once
pub fn began() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if let Some(log) = std::env::var_os(LOG) {
            write(&log, "ours\t");
        }
    });
}

/// Returns only if that is not wanted.
pub fn with_the_library(missing: &str) {
    let Some(log) = std::env::var_os(LOG) else {
        return;
    };
    write(&log, &format!("library\t{missing}"));
    let mut read = std::mem::take(&mut *INPUT.lock().unwrap());
    if !read.is_empty() {
        let mut ends = [0; 2];
        assert_eq!(
            unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );
        let (from, mut to) = unsafe { (File::from_raw_fd(ends[0]), File::from_raw_fd(ends[1])) };
        let mut input = unsafe { File::from_raw_fd(0) };
        input.read_to_end(&mut read).unwrap();
        assert!(read.len() <= 65536, "more than a pipe holds");
        to.write_all(&read).unwrap();
        assert_eq!(unsafe { libc::dup2(from.as_raw_fd(), 0) }, 0);
        std::mem::forget(input);
    }
    let arguments = arguments();
    let e = Command::new("/proc/self/exe")
        .arg0(&arguments[0])
        .args(&arguments[1..])
        .env_remove("LD_LIBRARY_PATH")
        .env_remove(LOG)
        .exec();
    panic!("cannot start again: {e}");
}
