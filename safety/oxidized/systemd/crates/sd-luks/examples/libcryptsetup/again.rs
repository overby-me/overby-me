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

fn is_asked_for(any: &[&str]) -> bool {
    let is = |a: &OsString, b: &str| {
        a == b
            || a.to_string_lossy()
                .split_once('=')
                .is_some_and(|a| a.0 == b)
    };
    arguments().iter().any(|a| any.iter().any(|b| is(a, b)))
}

/// Before it asks somebody at a terminal for something, who would be asked again by the library.
pub fn loaded_luks1() {
    if is_asked_for(&[
        "luksKillSlot",
        "luksRemoveKey",
        "luksAddKey",
        "luksChangeKey",
        "luksErase",
        "erase",
    ]) {
        with_the_library("changing the slots of LUKS1");
    }
}

/// The library can say what was wrong with a reencryption, and changes that.
pub fn loaded_reencryption() {
    if is_asked_for(&["repair"]) {
        with_the_library("repairing a reencryption");
    }
}

/// For each program once
pub fn began() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if let Some(log) = std::env::var_os(LOG) {
            write(&log, "ours\t");
        }
        // It would only find out after it has made a header or a slot for the new key, and then there were two of them.
        let ours = is_asked_for(&["--encrypt"])
            && is_asked_for(&["--reduce-device-size"])
            && !is_asked_for(&["--header", "--resilience", "--hotzone-size"]);
        if is_asked_for(&["reencrypt"]) && !ours {
            with_the_library("reencryption");
        }
        // These would ask questions first, and then again.
        if is_asked_for(&["luksFormat"]) && is_asked_for(&["luks1"]) {
            with_the_library("crypt_format() of LUKS1");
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
