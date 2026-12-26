//! SELinux without libselinux: reading contexts, setting them explicitly, computing the one of a new
//! process. Looking up which label a path is to have needs a database only that library can read, so
//! there are no functions for that; new inodes get what the policy in the kernel says.

use crate::fd_util::format_proc_fd_path;
use crate::fileio::{WriteStringFileFlags, read_one_line_file, write_string_file};
use crate::filesystems::SELINUX_MAGIC;
use crate::log::{LOG_ERR, LOG_WARNING};
use crate::parse_util::safe_atou;
use crate::stat_util::path_is_fs_type;
use crate::string_util::strna;
use crate::xattr_util::getxattr_malloc;
use crate::{Errno, Result};
use nix::NixPath;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::atomic::{AtomicI8, Ordering};

const XATTR_NAME: &str = "security.selinux";

static CACHED_USE: AtomicI8 = AtomicI8::new(-1);

pub fn mac_selinux_use() -> bool {
    match CACHED_USE.load(Ordering::Relaxed) {
        -1 => {
            let b = path_is_fs_type("/sys/fs/selinux", SELINUX_MAGIC) == Ok(true);
            CACHED_USE.store(b.into(), Ordering::Relaxed);
            b
        }
        b => b > 0,
    }
}

/// Makes [`mac_selinux_use`] look again.
pub fn mac_selinux_retest() {
    CACHED_USE.store(-1, Ordering::Relaxed);
}

pub fn mac_selinux_enforcing() -> bool {
    mac_selinux_use() && read_one_line_file("/sys/fs/selinux/enforce").is_ok_and(|s| s == "1")
}

/// Logs a failure, which only counts if the policy is enforced.
fn enforcing_errno(e: Errno, message: &str) -> Result {
    let enforcing = mac_selinux_enforcing();
    log_full_errno!(
        if enforcing { LOG_ERR } else { LOG_WARNING },
        e,
        "{message}"
    );
    if enforcing { Err(e) } else { Ok(()) }
}

/// Contexts are stored with their trailing NUL.
fn context_from_bytes(mut b: Vec<u8>) -> Result<String> {
    if let Some(n) = b.iter().position(|b| *b == 0) {
        b.truncate(n);
    }
    let s = String::from_utf8(b).map_err(|_e| Errno::EILSEQ)?;
    if s.is_empty() {
        Err(Errno::EOPNOTSUPP)
    } else {
        Ok(s)
    }
}

fn getfilecon(path: &str) -> Result<String> {
    context_from_bytes(getxattr_malloc(path, XATTR_NAME)?)
}

fn setfilecon(path: &str, label: &str) -> Result {
    let value = [label.as_bytes(), b"\0"].concat();
    let r = path.with_nix_path(|p| {
        // SAFETY: path, name and value outlive the call.
        unsafe {
            libc::setxattr(
                p.as_ptr(),
                c"security.selinux".as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        }
    })?;
    Errno::result(r).map(drop)
}

pub fn mac_selinux_apply(path: &str, label: &str) -> Result {
    if !mac_selinux_use() {
        return Ok(());
    }
    setfilecon(path, label).or_else(|e| {
        enforcing_errno(
            e,
            &format!("Failed to set SELinux security context {label} on path {path}"),
        )
    })
}

pub fn mac_selinux_apply_fd(fd: BorrowedFd, path: Option<&str>, label: &str) -> Result {
    if !mac_selinux_use() {
        return Ok(());
    }
    let proc_path = format_proc_fd_path(fd);
    if getfilecon(&proc_path).is_ok_and(|l| l == label) {
        return Ok(());
    }
    setfilecon(&proc_path, label).or_else(|e| {
        enforcing_errno(
            e,
            &format!(
                "Failed to set SELinux security context {label} on path {}",
                strna(path)
            ),
        )
    })
}

fn read_attr(name: &str) -> Result<String> {
    let b = std::fs::read(format!("/proc/thread-self/attr/{name}"))
        .map_err(|e| crate::errno::errno_of(&e))?;
    context_from_bytes(b)
}

/// Without a label the attribute is reset, i.e. the policy decides.
fn write_attr(name: &str, label: Option<&str>) -> Result {
    let fd = open(
        format!("/proc/thread-self/attr/{name}").as_str(),
        OFlag::O_RDWR | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    let value = label.map_or(Vec::new(), |l| [l.as_bytes(), b"\0"].concat());
    nix::unistd::write(&fd, &value).map(drop)
}

fn process_class() -> Result<u32> {
    let index =
        read_one_line_file("/sys/fs/selinux/class/process/index").map_err(|_e| Errno::ENOSYS)?;
    safe_atou(&index)
}

/// The context of a process with the context `scon` that executes a file with the context `tcon`.
fn compute_create(scon: &str, tcon: &str) -> Result<String> {
    // Both on the same descriptor: the answer belongs to the question.
    let fd = open(
        "/sys/fs/selinux/create",
        OFlag::O_RDWR | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    nix::unistd::write(
        &fd,
        format!("{scon} {tcon} {}", process_class()?).as_bytes(),
    )?;
    let mut buf = vec![0; 4096];
    let n = nix::unistd::read(&fd, &mut buf)?;
    buf.truncate(n);
    context_from_bytes(buf)
}

/// `EOPNOTSUPP` if SELinux is not in use.
fn insist_on_use() -> Result {
    if mac_selinux_use() {
        Ok(())
    } else {
        Err(Errno::EOPNOTSUPP)
    }
}

pub fn mac_selinux_get_our_label() -> Result<String> {
    insist_on_use()?;
    read_attr("current")
}

/// The label a socket needs so that the program can use it.
pub fn mac_selinux_get_create_label_from_exe(exe: &str) -> Result<String> {
    insist_on_use()?;
    compute_create(&read_attr("current")?, &getfilecon(exe)?)
}

pub fn mac_selinux_get_peer_label(socket_fd: BorrowedFd) -> Result<String> {
    insist_on_use()?;
    let mut buf = vec![0u8; 4096];
    let mut n = buf.len() as libc::socklen_t;
    // SAFETY: the buffer is as large as the length says.
    Errno::result(unsafe {
        libc::getsockopt(
            socket_fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERSEC,
            buf.as_mut_ptr().cast(),
            &raw mut n,
        )
    })?;
    buf.truncate(n as usize);
    context_from_bytes(buf)
}

/// A context for the program with the sensitivity of the peer: `user:role:type:range`.
pub fn mac_selinux_get_child_mls_label(
    socket_fd: BorrowedFd,
    exe: &str,
    exec_label: Option<&str>,
) -> Result<String> {
    insist_on_use()?;
    let (mycon, peercon) = (
        read_attr("current")?,
        mac_selinux_get_peer_label(socket_fd)?,
    );
    let fcon = match exec_label {
        Some(l) => l.to_owned(),
        None => getfilecon(exe)?,
    };
    let range = peercon.splitn(4, ':').nth(3).ok_or(Errno::EINVAL)?;
    let base: Vec<_> = mycon.splitn(4, ':').take(3).collect();
    compute_create(&format!("{}:{range}", base.join(":")), &fcon)
}

/// The label of what this thread creates until [`mac_selinux_create_file_clear`].
pub fn mac_selinux_create_file_prepare_label(path: Option<&str>, label: Option<&str>) -> Result {
    let Some(label) = label.filter(|_| mac_selinux_use()) else {
        return Ok(());
    };
    write_attr("fscreate", Some(label)).or_else(|e| {
        let path = strna(path);
        enforcing_errno(
            e,
            &format!("Failed to set specified SELinux security context '{label}' for '{path}'"),
        )
    })
}

pub fn mac_selinux_create_file_clear() {
    if mac_selinux_use() {
        let _ = write_attr("fscreate", None);
    }
}

/// The label of the sockets this thread creates until [`mac_selinux_create_socket_clear`].
pub fn mac_selinux_create_socket_prepare(label: &str) -> Result {
    if !mac_selinux_use() {
        return Ok(());
    }
    write_attr("sockcreate", Some(label)).or_else(|e| {
        enforcing_errno(
            e,
            &format!("Failed to set SELinux security context {label} for sockets"),
        )
    })
}

pub fn mac_selinux_create_socket_clear() {
    if mac_selinux_use() {
        let _ = write_attr("sockcreate", None);
    }
}

/// `setexeccon_raw()`: the label of the program this thread executes next.
pub fn mac_selinux_set_exec_label(label: Option<&str>) -> Result {
    insist_on_use()?;
    write_attr("exec", label)
}

/// `setcon_raw()`
pub fn mac_selinux_set_our_label(label: &str) -> Result {
    insist_on_use()?;
    write_string_file(
        "/proc/thread-self/attr/current",
        label,
        WriteStringFileFlags::DISABLE_BUFFER | WriteStringFileFlags::AVOID_NEWLINE,
    )
}
