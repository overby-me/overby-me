//! `procattr.c`: contexts of processes, and what the ones of new things are to be.

use std::cell::RefCell;
use std::fs::File;

use nix::unistd::{gettid, read, write};

use super::{io, until_nul};
use crate::{Errno, Result};

#[derive(Clone, Copy)]
enum Attribute {
    Current,
    Exec,
    FsCreate,
    SockCreate,
}

impl Attribute {
    fn name(self) -> &'static str {
        ["current", "exec", "fscreate", "sockcreate"][self as usize]
    }
}

thread_local! {
    /// What this thread has set, which saves asking and setting it again.
    static SET: RefCell<[Option<Option<String>>; 4]> = const { RefCell::new([const { None }; 4]) };
}

fn open(attribute: Attribute, writable: bool) -> Result<File> {
    let name = attribute.name();
    let open = |path: String| File::options().read(true).write(writable).open(path);
    match open(format!("/proc/thread-self/attr/{name}")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            io(open(format!("/proc/self/task/{}/attr/{name}", gettid())))
        }
        r => io(r),
    }
}

/// `None` if there is nothing in it.
fn get(file: &File) -> Result<Option<String>> {
    let mut buf = [0; 4095];
    let n = loop {
        match read(file, &mut buf) {
            Err(Errno::EINTR) => {}
            r => break r?,
        }
    };
    Ok((n > 0).then(|| until_nul(&buf[..n])))
}

fn set(attribute: Attribute, label: Option<&str>) -> Result {
    let unchanged = SET.with_borrow(|set| {
        set[attribute as usize]
            .as_ref()
            .is_some_and(|old| old.as_deref() == label)
    });
    if unchanged {
        return Ok(());
    }
    let value = label.map(super::cstring).transpose()?;
    let value = value.as_ref().map_or(&b""[..], |v| v.as_bytes_with_nul());
    let file = open(attribute, true)?;
    loop {
        match write(&file, value) {
            Err(Errno::EINTR) => {}
            r => {
                r?;
                break;
            }
        }
    }
    SET.with_borrow_mut(|set| set[attribute as usize] = Some(label.map(str::to_owned)));
    Ok(())
}

/// Our own context. `None` if there is none, for example because another security module has the file.
pub fn getcon() -> Result<Option<String>> {
    let known = SET.with_borrow(|set| set[Attribute::Current as usize].clone().flatten());
    if known.is_some() {
        return Ok(known);
    }
    get(&open(Attribute::Current, false)?)
}

pub fn getpidcon(pid: libc::pid_t) -> Result<Option<String>> {
    if pid <= 0 {
        return Err(Errno::EINVAL);
    }
    get(&io(File::open(format!("/proc/{pid}/attr/current")))?)
}

pub fn setcon(label: &str) -> Result {
    set(Attribute::Current, Some(label))
}

/// The context of the program that this thread executes next.
pub fn setexeccon(label: &str) -> Result {
    set(Attribute::Exec, Some(label))
}

/// What this thread creates in file systems from now on. `None` leaves it to the policy.
pub fn setfscreatecon(label: Option<&str>) -> Result {
    set(Attribute::FsCreate, label)
}

pub fn setsockcreatecon(label: Option<&str>) -> Result {
    set(Attribute::SockCreate, label)
}
