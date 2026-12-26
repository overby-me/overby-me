use super::*;
use crate::fd_util::fd_get_path;
use crate::socket_address::setsockopt_int;
use crate::socket_util::{sendmsg_fds, socketpair};
use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};

fn pair() -> (OwnedFd, OwnedFd) {
    let (a, b) = socketpair(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0).unwrap();
    setsockopt_int(a.as_fd(), libc::SOL_SOCKET, libc::SO_PASSCRED, 1).unwrap();
    (a, b)
}

fn send(fd: &OwnedFd, text: &[u8], fds: &[BorrowedFd<'_>]) {
    sendmsg_fds(fd.as_fd(), &[text], fds, None, 0).unwrap();
}

// The messages of upstream's test-notify-recv.c.
#[test]
fn message_comes_with_sender_and_descriptors() {
    let (receiver, sender) = pair();
    send(&sender, b"FIRST_MESSAGE=1", &[]);
    let (tmp, null) = (
        File::open("/tmp").unwrap(),
        File::open("/dev/null").unwrap(),
    );
    send(
        &sender,
        b"SECOND_MESSAGE=1\nADDITIONAL_DATA=hoge",
        &[tmp.as_fd(), null.as_fd()],
    );

    let m = notify_recv_with_fds_strv(receiver.as_fd()).unwrap();
    assert_eq!(m.tags, ["FIRST_MESSAGE=1"]);
    assert!(m.fds.is_empty());
    let pid = std::process::id() as i32;
    let (uid, gid) = (
        nix::unistd::getuid().as_raw(),
        nix::unistd::getgid().as_raw(),
    );
    assert_eq!(
        (m.ucred.pid, m.ucred.uid, m.ucred.gid, m.pidref.pid),
        (pid, uid, gid, pid)
    );

    let m = notify_recv_with_fds_strv(receiver.as_fd()).unwrap();
    assert_eq!(m.tags, ["SECOND_MESSAGE=1", "ADDITIONAL_DATA=hoge"]);
    let mut paths: Vec<_> = m
        .fds
        .iter()
        .map(|fd| fd_get_path(m.fds.get(fd).unwrap()).unwrap())
        .collect();
    // The set is ordered by number, and other threads decide which numbers are free.
    paths.sort();
    assert_eq!(paths, ["/dev/null", "/tmp"]);

    assert_eq!(
        notify_recv_with_fds_strv(receiver.as_fd()).err(),
        Some(Errno::EAGAIN)
    );
}

#[test]
fn nul_is_only_tolerated_at_the_end() {
    let (receiver, sender) = pair();
    send(&sender, b"READY=1\0", &[]);
    assert_eq!(
        notify_recv_with_fds_strv(receiver.as_fd()).unwrap().tags,
        ["READY=1"]
    );

    send(&sender, b"READY=1\0STATUS=x", &[]);
    assert_eq!(
        notify_recv_with_fds_strv(receiver.as_fd()).err(),
        Some(Errno::EAGAIN)
    );
}

#[test]
fn invalid_utf8_only_spoils_its_own_line() {
    let (receiver, sender) = pair();
    send(&sender, b"STATUS=\xff\nREADY=1", &[]);
    assert_eq!(
        notify_recv_with_fds_strv(receiver.as_fd()).unwrap().tags,
        ["READY=1"]
    );
}
