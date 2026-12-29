//! What libselinux 3.11 does for systemd, translated from its sources, which are in the public domain: "This library (libselinux) is
//! public domain software, i.e. not copyrighted" (its file LICENSE).
//!
//! There is: the mode and the policy of the running system, loading a policy, contexts of processes, files and sockets, the labels
//! that a policy has for paths, and questions to the policy with their reports. There is not: contexts that are translated for people
//! (mcstransd), users and logins, booleans, other databases of labels than that of files, and restorecon.
//!
//! [`access`] is written anew, as the cache in `avc.c` says that it is derived from the kernel's.

use std::ffi::CString;
use std::fs::File;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use nix::errno::Errno as NixErrno;
use nix::sys::statfs::statfs;
use nix::sys::statvfs::{FsFlags, statvfs};
use nix::unistd::{AccessFlags, access as file_access, read, write};

use crate::errno::errno_of;
use crate::{Errno, Result};

mod access;
mod attributes;
mod context;
mod file_contexts;
mod policy;
mod status;

pub use access::{Audit, LogKind, avc_open, class_is_known, selinux_check_access, set_log};
pub use attributes::{getcon, getpidcon, setcon, setexeccon, setfscreatecon, setsockcreatecon};
pub use context::Context;
pub use file_contexts::FileContexts;
pub use policy::{NotLoaded, selinux_init_load_policy};
pub use status::{
    selinux_status_close, selinux_status_getenforce, selinux_status_open, selinux_status_policyload,
};

const SELINUXFS: &str = "selinuxfs";
const SELINUX_MAGIC: u32 = 0xf97c_ff8c;
const SELINUXMNT: &str = "/sys/fs/selinux";
const OLDSELINUXMNT: &str = "/selinux";

/// Where policies are
pub const SELINUXDIR: &str = "/etc/selinux/";
const SELINUXCONFIG: &str = "/etc/selinux/config";
const SELINUXDEFAULT: &str = "targeted";

const XATTR_NAME_SELINUX: &std::ffi::CStr = c"security.selinux";
/// How long a context usually is at most
const INITCONTEXTLEN: usize = 255;

struct System {
    /// Where the kernel's interface is mounted
    mount: Option<Arc<str>>,
    has_config: bool,
}

static SYSTEM: Mutex<Option<System>> = Mutex::new(None);
static POLICY_ROOT: Mutex<Option<Arc<str>>> = Mutex::new(None);

fn io<T>(r: std::io::Result<T>) -> Result<T> {
    r.map_err(|e| errno_of(&e))
}

fn lock<T>(m: &'static Mutex<T>) -> MutexGuard<'static, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What is mounted there: nothing of interest, or the interface, which is of no use if it is read-only, as in a container.
fn selinuxfs_at(path: &str) -> Option<Option<Arc<str>>> {
    let st = statfs(path).ok()?;
    if st.filesystem_type().0 as u32 != SELINUX_MAGIC {
        return None;
    }
    let flags = statvfs(path).ok()?.flags();
    Some((!flags.contains(FsFlags::ST_RDONLY)).then(|| path.into()))
}

/// True if in doubt.
fn selinuxfs_exists() -> bool {
    std::fs::read_to_string("/proc/filesystems").map_or(true, |s| s.contains(SELINUXFS))
}

fn find_selinuxfs() -> Option<Arc<str>> {
    if let Some(mount) = selinuxfs_at(SELINUXMNT).or_else(|| selinuxfs_at(OLDSELINUXMNT)) {
        return mount;
    }
    if !selinuxfs_exists() {
        return None;
    }
    let mounts = std::fs::read("/proc/mounts").ok()?;
    let mounts = String::from_utf8_lossy(&mounts);
    let path = mounts.lines().find_map(|line| {
        let mut fields = line.split(' ').skip(1);
        let path = fields.next()?;
        (fields.next() == Some(SELINUXFS)).then_some(path)
    })?;
    selinuxfs_at(path)?
}

fn system<T>(f: impl FnOnce(&mut System) -> T) -> T {
    let mut system = lock(&SYSTEM);
    f(system.get_or_insert_with(|| System {
        mount: find_selinuxfs(),
        has_config: file_access(SELINUXCONFIG, AccessFlags::F_OK).is_ok(),
    }))
}

/// Looks where the interface of the kernel is, once and for all. To be called before the root directory becomes another one.
pub fn prepare() {
    system(|_| ());
}

pub fn is_selinux_enabled() -> bool {
    system(|s| s.mount.is_some() && s.has_config)
}

fn interface(name: &str) -> Result<String> {
    let mount = system(|s| s.mount.clone()).ok_or(Errno::ENOENT)?;
    Ok(format!("{mount}/{name}"))
}

/// A number from the interface. All of them fit into 19 characters.
fn read_number(name: &str) -> Result<i64> {
    let file = io(File::open(interface(name)?))?;
    let mut buf = [0; 19];
    let n = read(&file, &mut buf)?;
    first_number(&buf[..n]).ok_or(Errno::EINVAL)
}

/// `sscanf(s, "%d")`
fn first_number(s: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(s).ok()?.trim_ascii_start();
    let digits = s.strip_prefix(['-', '+']).unwrap_or(s);
    let n = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    s[..s.len() - digits.len() + n].parse().ok()
}

fn write_interface(name: &str, contents: &[u8]) -> Result {
    let file = io(File::options()
        .read(true)
        .write(true)
        .open(interface(name)?))?;
    // In one piece, or the kernel does not take it.
    write(&file, contents)?;
    Ok(())
}

/// Asks the policy. Question and answer have at most a page.
fn ask(name: &str, question: &str) -> Result<String> {
    let file = io(File::options()
        .read(true)
        .write(true)
        .open(interface(name)?))?;
    if question.len() >= 4096 {
        return Err(Errno::EOVERFLOW);
    }
    write(&file, question.as_bytes())?;
    let mut buf = [0; 4095];
    let n = read(&file, &mut buf)?;
    Ok(until_nul(&buf[..n]))
}

fn until_nul(s: &[u8]) -> String {
    let len = s.iter().position(|c| *c == 0).unwrap_or(s.len());
    String::from_utf8_lossy(&s[..len]).into_owned()
}

pub fn security_getenforce() -> Result<bool> {
    read_number("enforce").map(|n| n != 0)
}

fn security_setenforce(enforce: bool) -> Result {
    write_interface("enforce", if enforce { b"1" } else { b"0" })
}

/// Whether what the policy does not know is forbidden
fn security_deny_unknown() -> Result<bool> {
    read_number("deny_unknown").map(|n| n != 0)
}

/// The mode in the configuration. `None` for "disabled", an error if there is none.
fn selinux_getenforcemode() -> Result<Option<bool>> {
    let config = io(std::fs::read(SELINUXCONFIG))?;
    enforce_mode_of(&config).ok_or(Errno::ENOENT)
}

fn enforce_mode_of(config: &[u8]) -> Option<Option<bool>> {
    config.split(|c| *c == b'\n').find_map(|line| {
        let value = line.strip_prefix(b"SELINUX=")?.trim_ascii_start();
        let is = |word: &[u8]| {
            value
                .get(..word.len())
                .is_some_and(|v| v.eq_ignore_ascii_case(word))
        };
        if is(b"enforcing") {
            Some(Some(true))
        } else if is(b"permissive") {
            Some(Some(false))
        } else if is(b"disabled") {
            Some(None)
        } else {
            None
        }
    })
}

fn policy_type_of(config: &[u8]) -> Option<String> {
    const TAG: &[u8] = b"SELINUXTYPE=";
    let value = config.split(|c| *c == b'\n').rev().find_map(|line| {
        let line = line.trim_ascii_start();
        let (tag, value) = line.split_at_checked(TAG.len())?;
        tag.eq_ignore_ascii_case(TAG).then_some(value)
    })?;
    let value = value.trim_ascii_start();
    let end = value
        .iter()
        .rposition(|c| !c.is_ascii_whitespace() && !c.is_ascii_control())
        .map_or(value.len().min(1), |n| n + 1);
    Some(String::from_utf8_lossy(&value[..end]).into_owned())
}

/// The directory of the policy that is configured, for example `/etc/selinux/targeted`. Remembered until a policy is loaded.
pub fn selinux_policy_root() -> Arc<str> {
    let mut root = lock(&POLICY_ROOT);
    let root = root.get_or_insert_with(|| {
        let config = std::fs::read(SELINUXCONFIG).unwrap_or_default();
        let policy = policy_type_of(&config).unwrap_or_else(|| SELINUXDEFAULT.into());
        format!("{SELINUXDIR}{policy}").into()
    });
    Arc::clone(root)
}

fn selinux_reset_config() {
    *lock(&POLICY_ROOT) = None;
}

/// Calls something that fills a buffer until that is large enough.
fn with_buffer(mut get: impl FnMut(&mut [u8]) -> Result<usize>) -> Result<String> {
    let mut buf = vec![0; INITCONTEXTLEN];
    let mut n = get(&mut buf);
    if n == Err(Errno::ERANGE) {
        buf = vec![0; get(&mut [])?];
        n = get(&mut buf);
    }
    match n? {
        0 => Err(Errno::ENOTSUP),
        n => Ok(until_nul(&buf[..n])),
    }
}

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_e| Errno::EINVAL)
}

/// The label of a file, or of what a link leads to.
pub fn getfilecon(path: &str) -> Result<String> {
    let path = cstring(path)?;
    with_buffer(|buf| {
        // SAFETY: strings, and a buffer of this size.
        let n = unsafe {
            libc::getxattr(
                path.as_ptr(),
                XATTR_NAME_SELINUX.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        Ok(NixErrno::result(n)? as usize)
    })
}

/// Also takes descriptors that were opened with `O_PATH`.
pub fn fgetfilecon(fd: BorrowedFd) -> Result<String> {
    let r = with_buffer(|buf| {
        // SAFETY: a string, and a buffer of this size.
        let n = unsafe {
            libc::fgetxattr(
                fd.as_raw_fd(),
                XATTR_NAME_SELINUX.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        Ok(NixErrno::result(n)? as usize)
    });
    if r != Err(Errno::EBADF) {
        return r;
    }
    getfilecon(&format!("/proc/self/fd/{}", fd.as_raw_fd()))
        .map_err(|e| if e == Errno::ENOENT { Errno::EBADF } else { e })
}

/// The label of a file, or of what a link leads to.
pub fn setfilecon(path: &str, label: &str) -> Result {
    let c_path = cstring(path)?;
    let c_label = cstring(label)?;
    let value = c_label.as_bytes_with_nul();
    // SAFETY: strings, and a value of this size.
    let r = unsafe {
        libc::setxattr(
            c_path.as_ptr(),
            XATTR_NAME_SELINUX.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    match Errno::result(r) {
        Ok(_) => Ok(()),
        // The mount has one label for all, which may be the right one.
        Err(Errno::ENOTSUP) if getfilecon(path).is_ok_and(|old| old == label) => Ok(()),
        Err(e) => Err(e),
    }
}

/// The context of the process at the other end.
pub fn getpeercon(fd: BorrowedFd) -> Result<String> {
    let mut size = INITCONTEXTLEN + 1;
    loop {
        let mut buf = vec![0_u8; size];
        let mut len = size as libc::socklen_t;
        // SAFETY: a buffer of this size.
        let r = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERSEC,
                buf.as_mut_ptr().cast(),
                &raw mut len,
            )
        };
        let len = len as usize;
        match Errno::result(r) {
            Err(Errno::ERANGE) if len > size => size = len,
            Err(e) => return Err(e),
            Ok(_) => return Ok(until_nul(&buf[..len.min(size)])),
        }
    }
}

/// What the context of a new object is, for example of a process that a program with the context `tcon` turns into.
pub fn security_compute_create(scon: &str, tcon: &str, class: &str) -> Result<String> {
    let class = access::class_value(class)?;
    ask("create", &format!("{scon} {tcon} {class}"))
}

#[cfg(test)]
#[path = "../tests/selinux.rs"]
mod tests;
