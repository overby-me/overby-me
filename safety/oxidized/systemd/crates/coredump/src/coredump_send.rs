//! `src/coredump/coredump-send.c`: passes a core file on, to the service or into the container it comes from.

use std::io::IoSlice;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

use nix::fcntl::AT_FDCWD;
use nix::sys::socket::{
    AddressFamily, ControlMessage, MsgFlags, SockFlag, SockType, UnixCredentials, sendmsg, socket,
    socketpair,
};
use sd_basic::cgroup_util::{
    cg_has_coredump_receive, cg_is_delegated, cg_path_get_unit_path, cg_pidref_get_path,
};
use sd_basic::fs_util::access_nofollow;
use sd_basic::namespace_util::{
    NamespaceSelection, NamespaceType, namespace_get_leader, pidref_namespace_open,
};
use sd_basic::path_util::path_extract_directory;
use sd_basic::pidfd_util::{PIDFD_INFO_COREDUMP, PIDFD_INFO_EXIT, pidfd_get_info};
use sd_basic::pidref::{
    PidRef, pidref_equal, pidref_is_set, pidref_kill, pidref_set_pid, pidref_set_pidfd_consume,
};
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, namespace_fork, pidref_wait_for_terminate_and_check,
};
use sd_basic::socket_address::setsockopt_int;
use sd_basic::socket_util::{cmsg_space, connect_unix_path, recvmsg_safe, send_one_fd};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_warning_errno};

use crate::coredump_context::{
    CoredumpContext, PIDFD_COREDUMPED, SUID_DUMP_USER, coredump_context_build_iovw,
    iovw_put_string_field,
};

const COREDUMP_SOCKET: &str = "/run/systemd/coredump";

/// Sends one message per field. A field that is too large is cut in half until it fits, and gets three dots.
fn send_field(fd: BorrowedFd<'_>, iovec: &[u8]) -> Result {
    let mut iov = vec![IoSlice::new(iovec)];
    let mut len = iovec.len();
    loop {
        match sendmsg::<()>(fd.as_raw_fd(), &iov, &[], MsgFlags::MSG_NOSIGNAL, None) {
            Ok(_) => return Ok(()),
            Err(Errno::EMSGSIZE | Errno::ENOBUFS) if len > 0 => {
                len /= 2;
                iov = vec![IoSlice::new(&iovec[..len]), IoSlice::new(b"...")];
            }
            Err(e) => return Err(e),
        }
    }
}

/// Sends everything to `systemd-coredump.socket`, see [`crate::coredump_receive`] for the format.
pub fn coredump_send(context: &CoredumpContext) -> Result {
    let fd = socket(
        AddressFamily::Unix,
        SockType::SeqPacket,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .map_err(|e| log_error_errno!(e, "Failed to create coredump socket"))?;
    connect_unix_path(fd.as_fd(), AT_FDCWD, COREDUMP_SOCKET)
        .map_err(|e| log_error_errno!(e, "Failed to connect to coredump service"))?;

    for iovec in &context.iovw {
        send_field(fd.as_fd(), iovec)
            .map_err(|e| log_error_errno!(e, "Failed to send coredump datagram"))?;
    }

    let send = |sent: BorrowedFd<'_>, what: &str| {
        send_one_fd(fd.as_fd(), sent, 0).map_err(|e| log_error_errno!(e, "Failed to send {what}"))
    };
    let input_fd = context.input_fd.as_ref().ok_or(Errno::EBADF)?;
    send(input_fd.as_fd(), "coredump fd")?;
    let Some(pidfd) = context
        .pidref
        .pidfd()
        .filter(|_| pidref_is_set(&context.pidref))
    else {
        return Ok(());
    };
    send(pidfd, "pidfd")?;
    let Some(mount_tree_fd) = &context.mount_tree_fd else {
        return Ok(());
    };
    send(mount_tree_fd.as_fd(), "mount tree fd")
}

/// Whether the container is alive and its manager wants to have the core files, i.e. has `Delegate=yes` and
/// `CoredumpReceive=yes`.
fn can_forward_coredump(pidref: &PidRef, leader: &PidRef) -> Result<bool> {
    if pidref_equal(pidref, leader) {
        log_debug!("The system service manager crashed.");
        return Ok(false);
    }

    pidref_kill(leader, 0).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to send kill(0) to the service manager, maybe it is crashed, ignoring"
        )
    })?;
    if let Some(fd) = leader.pidfd() {
        match pidfd_get_info(fd, PIDFD_INFO_EXIT | PIDFD_INFO_COREDUMP) {
            Ok(info) if info.mask & PIDFD_INFO_EXIT != 0 => {
                log_debug!("PID1 has already exited.");
                return Ok(false);
            }
            Ok(info)
                if info.mask & PIDFD_INFO_COREDUMP != 0
                    && info.coredump_mask & PIDFD_COREDUMPED != 0 =>
            {
                log_debug!("PID1 has already dumped core.");
                return Ok(false);
            }
            Ok(_) | Err(Errno::EOPNOTSUPP) => {}
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "ioctl(PIDFD_GET_INFO) for the service manager failed, maybe crashed, ignoring"
                ));
            }
        }
    }

    let cgroup = cg_pidref_get_path(leader)
        .map_err(|e| log_debug_errno!(e, "Failed to get cgroup of the leader process, ignoring"))?;
    let path = path_extract_directory(&cgroup).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to get the parent directory of \"{cgroup}\", ignoring"
        )
    })?;
    let unit = match cg_path_get_unit_path(&path) {
        Ok(unit) => unit,
        Err(Errno::ENXIO) => return Ok(false),
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to get unit path from cgroup \"{path}\", ignoring"
            ));
        }
    };
    let delegated = cg_is_delegated(&unit).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to determine if cgroup \"{unit}\" is delegated, ignoring"
        )
    })?;
    if !delegated {
        return Ok(false);
    }
    cg_has_coredump_receive(&unit).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to determine if cgroup \"{unit}\" can receive coredump, ignoring"
        )
    })
}

fn send_ucred(transport_fd: BorrowedFd<'_>, ucred: libc::ucred) -> Result {
    let ucred = UnixCredentials::from(ucred);
    let control = [ControlMessage::ScmCredentials(&ucred)];
    sendmsg::<()>(
        transport_fd.as_raw_fd(),
        &[],
        &control,
        MsgFlags::MSG_NOSIGNAL,
        None,
    )
    .map(drop)
}

fn receive_ucred(transport_fd: BorrowedFd<'_>) -> Result<libc::ucred> {
    recvmsg_safe(
        transport_fd,
        &mut [],
        cmsg_space(size_of::<libc::ucred>()),
        0,
    )?
    .ucred()
    .ok_or(Errno::EIO)
}

/// Runs in a process that has joined the namespaces of the container.
fn send_from_inside(context: &mut CoredumpContext, transport_fd: BorrowedFd<'_>) -> Result {
    access_nofollow(COREDUMP_SOCKET, libc::W_OK)
        .map_err(|e| log_error_errno!(e, "Cannot find coredump socket, exiting"))?;
    let ucred = receive_ucred(transport_fd)
        .map_err(|e| log_error_errno!(e, "Failed to receive ucred and fd"))?;
    context.pidref = pidref_set_pid(ucred.pid)
        .map_err(|e| log_error_errno!(e, "Failed to set pid to pidref"))?;
    context.uid = ucred.uid;
    context.gid = ucred.gid;

    // The number of the thread is that of the initial PID namespace, which must not leak.
    let tidref = std::mem::take(&mut context.tidref);
    if let Some(tidfd) = tidref.fd {
        match pidref_set_pidfd_consume(tidfd) {
            Ok(tidref) => context.tidref = tidref,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to acquire PidRef of TID [{}], ignoring",
                    tidref.pid
                );
            }
        }
    }

    coredump_context_build_iovw(context)?;
    iovw_put_string_field(&mut context.iovw, "COREDUMP_FORWARDED=", "1");
    coredump_send(context)
        .map_err(|e| log_error_errno!(e, "Failed to send iovec to coredump socket"))
}

/// Returns whether the container has the core file now.
pub fn coredump_send_to_container(context: &mut CoredumpContext) -> Result<bool> {
    if context.same_pidns {
        return Ok(false);
    }

    // An attacker could crash a SUID process or a daemon of root and quickly replace it with a process in a
    // namespace of his own, which would get the core file. Only with a pidfd is it certain whose core this is.
    if !context.got_pidfd && context.dumpable != SUID_DUMP_USER {
        return Ok(false);
    }

    let leader_pid = namespace_get_leader(&context.pidref, NamespaceType::Pid)
        .map_err(|e| log_error_errno!(e, "Failed to get namespace leader"))?;
    if !can_forward_coredump(&context.pidref, &leader_pid)? {
        return Ok(false);
    }

    // The kernel translates PID, UID and GID to those of the namespaces when they are sent as credentials and
    // received on the other side.
    let ucred = libc::ucred {
        pid: context.pidref.pid,
        uid: context.uid,
        gid: context.gid,
    };
    let (ours, theirs) = socketpair(
        AddressFamily::Unix,
        SockType::Datagram,
        None,
        SockFlag::SOCK_CLOEXEC,
    )
    .map_err(|e| log_error_errno!(e, "Failed to create socket pair"))?;
    setsockopt_int(theirs.as_fd(), libc::SOL_SOCKET, libc::SO_PASSCRED, 1)
        .map_err(|e| log_error_errno!(e, "Failed to set SO_PASSCRED"))?;

    let namespaces = pidref_namespace_open(&leader_pid, NamespaceSelection::all())
        .map_err(|e| log_error_errno!(e, "Failed to open namespaces of PID {}", leader_pid.pid))?;
    let child = namespace_fork(
        "(sd-coredumpns)",
        "(sd-coredump)",
        ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGTERM,
        namespaces.borrow(),
    )
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to fork into namespaces of PID {}",
            leader_pid.pid
        )
    })?;
    let child = match child {
        ForkResult::Parent(child) => child,
        ForkResult::Child(_) => {
            drop(ours);
            let r = send_from_inside(context, theirs.as_fd());
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe {
                libc::_exit(if r.is_ok() {
                    libc::EXIT_SUCCESS
                } else {
                    libc::EXIT_FAILURE
                })
            }
        }
    };
    drop(theirs);

    send_ucred(ours.as_fd(), ucred)
        .map_err(|e| log_error_errno!(e, "Failed to send metadata to container"))?;
    match pidref_wait_for_terminate_and_check(Some("(sd-coredumpns)"), &child, WaitFlags::LOG)? {
        libc::EXIT_SUCCESS => Ok(true),
        _ => Err(Errno::EPROTO),
    }
}
