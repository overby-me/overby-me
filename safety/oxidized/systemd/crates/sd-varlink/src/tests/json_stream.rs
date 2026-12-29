//! The tests of the JSON stream in `src/test/test-qmp-client.c`, with the delimiter of QEMU's machine protocol.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, fd_util::fd_nonblock};
use std::os::fd::AsFd;

use crate::json::Value;
use crate::json_stream::{JsonStream, Phase};
use crate::socket_util::send_with_fds;

fn stream(fd: impl Into<OwnedFd>) -> JsonStream {
    let fd = fd.into();
    fd_nonblock(fd.as_fd(), true).unwrap();
    let mut s = JsonStream::new(USEC_INFINITY).with_delimiter(b"\r\n");
    s.attach_fd(fd).unwrap();
    s
}

fn parse(s: &mut JsonStream) -> Option<Value> {
    s.parse().unwrap().map(|p| p.value)
}

fn eventfd(value: u32) -> OwnedFd {
    // SAFETY: takes numbers only.
    let fd = unsafe { libc::eventfd(value, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    // SAFETY: the descriptor is new.
    unsafe { OwnedFd::from_raw_fd(Errno::result(fd).unwrap()) }
}

fn eventfd_read(fd: OwnedFd) -> u64 {
    let mut value = [0; 8];
    std::fs::File::from(fd).read_exact(&mut value).unwrap();
    u64::from_ne_bytes(value)
}

#[test]
fn split_crlf_delimiter() {
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let mut s = stream(ours);

    theirs.write_all(b"{\"ok\":true}\r").unwrap();
    assert!(s.read().unwrap());
    assert_eq!(parse(&mut s), None);

    theirs.write_all(b"\n{\"two\":2}\r\n").unwrap();
    assert!(s.read().unwrap());
    assert_eq!(parse(&mut s).unwrap()["ok"], true);
    assert_eq!(parse(&mut s).unwrap()["two"], 2);
    assert!(!s.has_buffered_input());
}

#[test]
fn fd_passing_disconnect() {
    let (theirs, ours) = UnixStream::pair().unwrap();
    let mut s = stream(ours.try_clone().unwrap());
    s.set_allow_fd_passing_input(true, true).unwrap();

    // Closing it with unread data causes ECONNRESET. To look ahead must leave that to the call that reads.
    (&ours).write_all(b"x").unwrap();
    drop(theirs);
    assert!(s.read().unwrap());
    assert!(s.should_disconnect(Phase::Reading));
}

#[test]
fn fd_association_split_crlf_delimiter() {
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let mut s = stream(ours);
    s.set_allow_fd_passing_input(true, true).unwrap();

    theirs.write_all(b"{\"first\":true}\r").unwrap();
    assert!(s.read().unwrap());
    assert_eq!(parse(&mut s), None);

    // What is left of the first message must not bring the descriptor of the next one with it.
    theirs.write_all(b"\n").unwrap();
    let second = b"{\"second\":true}\r\n";
    assert_eq!(
        send_with_fds(theirs.as_raw_fd(), second, &[eventfd(7)]),
        Ok(second.len())
    );
    assert!(s.read().unwrap());
    assert_eq!(parse(&mut s).unwrap()["first"], true);
    assert_eq!(s.input_fds.len(), 0);

    assert!(s.read().unwrap());
    assert_eq!(parse(&mut s).unwrap()["second"], true);
    assert_eq!(s.input_fds.len(), 1);
    assert_eq!(eventfd_read(s.input_fds[0].take().unwrap()), 7);
    assert!(!s.has_buffered_input());
}

fn packet_batch(socket_type: SockType) {
    let (ours, theirs) = socketpair(
        AddressFamily::Unix,
        socket_type,
        None,
        SockFlag::SOCK_CLOEXEC,
    )
    .unwrap();
    let mut s = stream(ours);
    s.set_allow_fd_passing_input(true, true).unwrap();

    // Both are in one packet. Reading only as far as the first goes would lose the rest of it.
    let batch = b"{\"first\":true}\r\n{\"second\":true}\r\n";
    assert_eq!(
        send_with_fds(theirs.as_raw_fd(), batch, &[eventfd(7)]),
        Ok(batch.len())
    );
    assert!(s.read().unwrap());
    assert_eq!(parse(&mut s).unwrap()["first"], true);
    assert_eq!(s.input_fds.len(), 1);
    assert_eq!(eventfd_read(s.input_fds[0].take().unwrap()), 7);
    s.input_fds.clear();

    assert_eq!(parse(&mut s).unwrap()["second"], true);
    assert_eq!(s.input_fds.len(), 0);
    assert!(!s.has_buffered_input());
}

#[test]
fn seqpacket_batch() {
    packet_batch(SockType::SeqPacket);
}

#[test]
fn dgram_batch() {
    packet_batch(SockType::Datagram);
}
