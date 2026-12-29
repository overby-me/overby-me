use crate::env_util::{getenv, set_unset_env};
use crate::errno::{errno_is_not_supported, errno_is_privilege};
use crate::escape::shell_escape;
use crate::extract_word::ExtractFlags;
use crate::fd_util::{borrow_fd, fd_cloexec};
use crate::io_util::fd_wait_for_event;
use crate::parse_util::{parse_pid, safe_atoi, safe_atou64};
use crate::pidfd_util::pidfd_get_inode_id_self_cached;
use crate::process_util::getpid_cached;
use crate::socket_address::{getsockname, getsockopt_int};
use crate::socket_util::{
    Sockaddr, SocketAddress, bind, connect, fd_inc_sndbuf, socket, socket_address_parse_unix,
    socket_address_parse_vsock, socket_address_type_to_string,
};
use crate::string_util::strna;
use crate::strv::strv_split_full;
use crate::time::{Usec, timestamp_is_set};
use crate::{Errno, Result};
use nix::sys::socket::{
    ControlMessage, MsgFlags, Shutdown, SockaddrLike, SockaddrStorage, UnixCredentials, recv,
    sendmsg, shutdown,
};
use nix::unistd::{getegid, geteuid, getgid, getuid};
use std::io::IoSlice;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};

pub const SD_LISTEN_FDS_START: i32 = 3;

fn unsetenv_listen(unset_environment: bool) {
    if unset_environment {
        for name in [
            "LISTEN_PID",
            "LISTEN_PIDFDID",
            "LISTEN_FDS",
            "LISTEN_FDNAMES",
        ] {
            let _ = set_unset_env(name, None, true);
        }
    }
}

fn listen_fds() -> Result<i32> {
    let Some(e) = getenv("LISTEN_PID") else {
        return Ok(0);
    };
    if parse_pid(&e)? != getpid_cached() {
        return Ok(0);
    }
    // PIDs get reused, the inode numbers of pidfds do not.
    if let Some(e) = getenv("LISTEN_PIDFDID") {
        let pidfdid = safe_atou64(&e)?;
        if pidfd_get_inode_id_self_cached().is_ok_and(|own| own != pidfdid) {
            return Ok(0);
        }
    }
    let Some(e) = getenv("LISTEN_FDS") else {
        return Ok(0);
    };
    let n = safe_atoi(&e)?;
    if n <= 0 || n > i32::MAX - SD_LISTEN_FDS_START {
        return Err(Errno::EINVAL);
    }
    for fd in SD_LISTEN_FDS_START..SD_LISTEN_FDS_START + n {
        // SAFETY: only used for this call, which reports a descriptor that is not open.
        fd_cloexec(unsafe { borrow_fd(fd) }, true)?;
    }
    Ok(n)
}

/// How many descriptors were passed in, starting at 3. Sets `O_CLOEXEC` for them.
/// Whether the system was booted with systemd.
pub fn sd_booted() -> Result<bool> {
    // mount_setup() creates it, very early during boot.
    match crate::fs_util::access_nofollow("/run/systemd/system/", libc::F_OK) {
        Ok(()) => Ok(true),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn sd_listen_fds(unset_environment: bool) -> Result<i32> {
    let r = listen_fds();
    unsetenv_listen(unset_environment);
    r
}

/// As many names as there are descriptors.
pub fn sd_listen_fds_with_names(unset_environment: bool) -> Result<Vec<String>> {
    let names = getenv("LISTEN_FDNAMES")
        .map(|e| strv_split_full(&e, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS))
        .transpose()
        .inspect_err(|_| unsetenv_listen(unset_environment))?;
    let n = sd_listen_fds(unset_environment)? as usize;
    match names {
        _ if n == 0 => Ok(Vec::new()),
        Some(names) if names.len() != n => Err(Errno::EINVAL),
        Some(names) => Ok(names),
        None => Ok(vec!["unknown".into(); n]),
    }
}

/// What the kernel accepts in one message.
pub const SCM_MAX_FD: usize = 253;
const SNDBUF_SIZE: usize = 8 * 1024 * 1024;

/// A privileged port tells the receiver that the message comes from root.
fn vsock_bind_privileged_port(fd: BorrowedFd<'_>) -> Result {
    let mut r = Err(Errno::EADDRINUSE);
    for port in (1..1024).rev() {
        r = bind(
            fd,
            &Sockaddr::Vsock {
                cid: libc::VMADDR_CID_ANY,
                port,
            },
        );
        if r != Err(Errno::EADDRINUSE) {
            break;
        }
    }
    r
}

fn open_notify_socket(address: &SocketAddress, e: &str) -> Result<(OwnedFd, i32)> {
    let family = address.sockaddr.family();
    let type_string = |t| strna(socket_address_type_to_string(t)).to_owned();
    let mut socket_type = if address.socket_type == 0 {
        libc::SOCK_DGRAM
    } else {
        address.socket_type
    };
    let error = match socket(family, socket_type | libc::SOCK_CLOEXEC, 0) {
        Ok(fd) => return Ok((fd, socket_type)),
        Err(error) => error,
    };
    if !(errno_is_not_supported(error) || error == Errno::ENODEV)
        || family != libc::AF_VSOCK
        || address.socket_type > 0
    {
        return Err(log_debug_errno!(
            error,
            "Failed to open {} notify socket to '{e}'",
            type_string(socket_type)
        ));
    }

    // QEMU has no datagrams for AF_VSOCK.
    socket_type = libc::SOCK_SEQPACKET;
    let mut r = socket(family, socket_type | libc::SOCK_CLOEXEC, 0);
    if r.as_ref()
        .is_err_and(|error| errno_is_not_supported(*error))
    {
        socket_type = libc::SOCK_STREAM;
        r = socket(family, socket_type | libc::SOCK_CLOEXEC, 0);
    }
    r.map(|fd| (fd, socket_type)).map_err(|error| {
        log_debug_errno!(
            error,
            "Failed to open {} socket to '{e}'",
            type_string(socket_type)
        )
    })
}

fn pid_notify_with_fds_internal(
    pid: libc::pid_t,
    state: &[u8],
    fds: &[BorrowedFd<'_>],
) -> Result<bool> {
    // The kernel would only say EINVAL.
    if fds.len() > SCM_MAX_FD {
        return Err(Errno::E2BIG);
    }
    let Some(e) = getenv("NOTIFY_SOCKET") else {
        return Ok(false);
    };

    let address = match socket_address_parse_unix(&e) {
        Err(Errno::EPROTO) => socket_address_parse_vsock(&e),
        r => r,
    }
    .map_err(|error| {
        log_debug_errno!(
            error,
            "Address NOTIFY_SOCKET='{e}' is neither UNIX nor VSOCK, refusing"
        )
    })?;
    let is_vsock = match address.sockaddr {
        Sockaddr::Vsock {
            cid: libc::VMADDR_CID_ANY,
            ..
        } => {
            log_debug!("VSOCK address in NOTIFY_SOCKET='{e}' doesn't have CID, refusing.");
            return Err(Errno::EINVAL);
        }
        Sockaddr::Vsock { .. } => true,
        _ => false,
    };

    let (fd, socket_type) = open_notify_socket(&address, &e)?;
    if is_vsock
        && let Err(error) = vsock_bind_privileged_port(fd.as_fd())
        && !errno_is_privilege(error)
    {
        return Err(log_debug_errno!(
            error,
            "Failed to bind socket to privileged port"
        ));
    }
    let is_connected = matches!(socket_type, libc::SOCK_STREAM | libc::SOCK_SEQPACKET);
    if is_connected {
        connect(fd.as_fd(), &address.sockaddr)
            .map_err(|error| log_debug_errno!(error, "Failed to connect socket to '{e}'"))?;
    }
    let _ = fd_inc_sndbuf(fd.as_fd(), SNDBUF_SIZE);

    let (uid, gid) = (getuid(), getgid());
    let mut ucred = ((pid != 0 && pid != getpid_cached()) || uid != geteuid() || gid != getegid())
        .then(|| {
            UnixCredentials::from(libc::ucred {
                pid: if pid != 0 { pid } else { getpid_cached() },
                uid: uid.as_raw(),
                gid: gid.as_raw(),
            })
        });
    let raw = address.sockaddr.to_raw();
    // SAFETY: the pointer and the size are those of a valid address.
    let to = unsafe { SockaddrStorage::from_raw(raw.as_ptr(), Some(raw.len())) }
        .filter(|_| !is_connected);
    let mut raw_fds: Vec<RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();
    let mut rest = state;
    loop {
        let mut control = Vec::new();
        if !raw_fds.is_empty() {
            control.push(ControlMessage::ScmRights(&raw_fds));
        }
        control.extend(ucred.as_ref().map(ControlMessage::ScmCredentials));
        let n = match sendmsg(
            fd.as_raw_fd(),
            &[IoSlice::new(rest)],
            &control,
            MsgFlags::MSG_NOSIGNAL,
            to.as_ref(),
        ) {
            // Without the privileges to pretend to be somebody else we are ourselves.
            Err(_) if ucred.is_some() => {
                ucred = None;
                continue;
            }
            Err(error) => {
                return Err(log_debug_errno!(
                    error,
                    "Failed to send notify message to '{e}'"
                ));
            }
            Ok(n) => n,
        };
        if socket_type != libc::SOCK_STREAM && n < rest.len() {
            return Err(log_debug_errno!(
                Errno::EIO,
                "Incomplete notify message sent to '{e}'"
            ));
        }
        rest = &rest[n..];
        if rest.is_empty() {
            break;
        }
        raw_fds.clear();
        ucred = None;
    }

    if is_vsock && is_connected {
        // The end of the message is the end of the connection.
        shutdown(fd.as_raw_fd(), Shutdown::Write)
            .map_err(|error| log_debug_errno!(error, "Failed to shutdown notify socket"))?;
        let n = recv(fd.as_raw_fd(), &mut [0u8], MsgFlags::MSG_NOSIGNAL)
            .map_err(|error| log_debug_errno!(error, "Failed to wait for EOF on notify socket"))?;
        if n > 0 {
            log_debug!("Unexpectedly received data on notify socket.");
            return Err(Errno::EPROTO);
        }
    }

    log_debug!(
        "Notify message sent to '{e}': \"{}\"",
        shell_escape(state, "\"")
    );
    Ok(true)
}

fn unsetenv_notify(unset_environment: bool) {
    if unset_environment {
        let _ = set_unset_env("NOTIFY_SOCKET", None, true);
    }
}

/// Sends `state`, assignments separated by newlines, to the service manager, on behalf of `pid`
/// unless that is 0. Returns false if there is none.
pub fn sd_pid_notify_with_fds(
    pid: libc::pid_t,
    unset_environment: bool,
    state: impl AsRef<[u8]>,
    fds: &[BorrowedFd<'_>],
) -> Result<bool> {
    let r = pid_notify_with_fds_internal(pid, state.as_ref(), fds);
    unsetenv_notify(unset_environment);
    r
}

pub fn sd_pid_notify(pid: libc::pid_t, unset_environment: bool, state: &str) -> Result<bool> {
    sd_pid_notify_with_fds(pid, unset_environment, state, &[])
}

pub fn sd_notify(unset_environment: bool, state: &str) -> Result<bool> {
    sd_pid_notify_with_fds(0, unset_environment, state, &[])
}

fn notify_barrier(pid: libc::pid_t, timeout: Usec) -> Result<bool> {
    let (read, write) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC)?;
    if !pid_notify_with_fds_internal(pid, b"BARRIER=1", &[write.as_fd()])? {
        return Ok(false);
    }
    drop(write);
    // POLLHUP does not have to be asked for.
    if fd_wait_for_event(read.as_fd(), 0, timeout)? == 0 {
        Err(Errno::ETIMEDOUT)
    } else {
        Ok(true)
    }
}

/// Waits until all messages sent so far were processed.
pub fn sd_pid_notify_barrier(
    pid: libc::pid_t,
    unset_environment: bool,
    timeout: Usec,
) -> Result<bool> {
    let r = notify_barrier(pid, timeout);
    unsetenv_notify(unset_environment);
    r
}

pub fn sd_notify_barrier(unset_environment: bool, timeout: Usec) -> Result<bool> {
    sd_pid_notify_barrier(0, unset_environment, timeout)
}

fn is_socket_internal(
    fd: BorrowedFd<'_>,
    socket_type: i32,
    listening: Option<bool>,
) -> Result<bool> {
    let st = nix::sys::stat::fstat(fd)?;
    Ok(st.st_mode & libc::S_IFMT == libc::S_IFSOCK
        && (socket_type == 0
            || getsockopt_int(fd, libc::SOL_SOCKET, libc::SO_TYPE)? == socket_type)
        && listening.map_or(Ok(true), |l| {
            Ok::<_, Errno>((getsockopt_int(fd, libc::SOL_SOCKET, libc::SO_ACCEPTCONN)? != 0) == l)
        })?)
}

/// Family and type can be 0 for any.
pub fn sd_is_socket(
    fd: BorrowedFd<'_>,
    family: i32,
    socket_type: i32,
    listening: Option<bool>,
) -> Result<bool> {
    Ok(is_socket_internal(fd, socket_type, listening)?
        && (family == 0 || getsockname(fd)?.family() == family))
}

/// An abstract name has a NUL in front, the empty string is an unnamed socket.
pub fn sd_is_socket_unix(
    fd: BorrowedFd<'_>,
    socket_type: i32,
    listening: Option<bool>,
    path: Option<impl AsRef<[u8]>>,
) -> Result<bool> {
    if !is_socket_internal(fd, socket_type, listening)? {
        return Ok(false);
    }
    let Sockaddr::Unix(name) = getsockname(fd)? else {
        return Ok(false);
    };
    Ok(path.is_none_or(|p| match p.as_ref() {
        p @ ([] | [0, ..]) => name == p,
        p => name
            .strip_prefix(p)
            .is_some_and(|rest| rest.first() == Some(&0)),
    }))
}

/// How often the service manager wants to hear from us, `None` if it does not.
pub fn sd_watchdog_enabled(unset_environment: bool) -> Result<Option<Usec>> {
    let r = (|| {
        let Some(s) = getenv("WATCHDOG_USEC") else {
            return Ok(None);
        };
        let u = safe_atou64(&s)?;
        if !timestamp_is_set(u) {
            return Err(Errno::EINVAL);
        }
        match getenv("WATCHDOG_PID") {
            Some(p) if parse_pid(&p)? != getpid_cached() => Ok(None),
            _ => Ok(Some(u)),
        }
    })();
    if unset_environment {
        for name in ["WATCHDOG_USEC", "WATCHDOG_PID"] {
            let _ = set_unset_env(name, None, true);
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket_address::sockaddr_un_set_path;

    #[test]
    fn sockets_are_recognized() {
        let name = format!("@test-sd-daemon-{}", std::process::id());
        let fd = socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0).unwrap();
        bind(fd.as_fd(), &sockaddr_un_set_path(&name).unwrap()).unwrap();
        // SAFETY: on a descriptor of our own.
        Errno::result(unsafe { libc::listen(fd.as_raw_fd(), 1) }).unwrap();

        let path = name.replace('@', "\0");
        let is = |socket_type, listening, path| {
            sd_is_socket_unix(fd.as_fd(), socket_type, listening, path).unwrap()
        };
        assert!(is(libc::SOCK_STREAM, Some(true), Some(path.as_str())));
        assert!(is(0, None, None));
        assert!(!is(libc::SOCK_DGRAM, None, None));
        assert!(!is(0, Some(false), None));
        assert!(!is(0, None, Some("\0other")));
        assert!(!is(0, None, Some("")));

        assert_eq!(sd_is_socket(fd.as_fd(), libc::AF_UNIX, 0, None), Ok(true));
        assert_eq!(
            sd_is_socket(fd.as_fd(), libc::AF_NETLINK, 0, None),
            Ok(false)
        );
        let null = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(sd_is_socket(null.as_fd(), 0, 0, None), Ok(false));
    }
}
