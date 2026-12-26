use super::*;
use crate::tmpfile_util::open_tmpfile_unlinkable;
use nix::fcntl::OFlag;
use nix::unistd::{Whence, ftruncate, lseek};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;

fn tmpfile() -> OwnedFd {
    open_tmpfile_unlinkable(None, OFlag::O_RDWR | OFlag::O_CLOEXEC).unwrap()
}

fn pipe() -> (OwnedFd, OwnedFd) {
    nix::unistd::pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK).unwrap()
}

#[test]
fn sparse_write_leaves_holes_that_read_as_zeroes() {
    let fd = tmpfile();
    for s in [
        &b"test\0"[..],
        b"\0\0\0\0test\0\0\0\0\0",
        b"\0\0test\0\0\0\0\0",
        b"\0\0test\0\0\0test\0\0\0\0test\0\0\0\0\0test\0\0\0test\0\0\0\0test\0\0\0\0\0\0\0\0\0",
        b"test\0\0\0\0test\0",
    ] {
        lseek(&fd, 0, Whence::SeekSet).unwrap();
        ftruncate(&fd, 0).unwrap();
        assert_eq!(sparse_write(fd.as_fd(), s, 4), Ok(s.len()));
        assert_eq!(lseek(&fd, 0, Whence::SeekCur), Ok(s.len() as i64));
        // What is not written at the end is not in the file yet.
        ftruncate(&fd, s.len() as i64).unwrap();
        lseek(&fd, 0, Whence::SeekSet).unwrap();
        let mut check = Vec::new();
        File::from(fd.try_clone().unwrap())
            .read_to_end(&mut check)
            .unwrap();
        assert_eq!(check, s);
    }
}

#[test]
fn pwritev_full_takes_any_number_of_buffers() {
    let fd = tmpfile();
    assert_eq!(pwritev_full(fd.as_fd(), &[], 0), (0, Ok(())));
    assert_eq!(pwritev_full(fd.as_fd(), &[b""], 0), (0, Ok(())));

    let letters: Vec<u8> = (b'a'..=b'z')
        .cycle()
        .take(2 * libc::UIO_MAXIOV as usize)
        .collect();
    let mut iovec: Vec<&[u8]> = vec![b"abc", b""];
    iovec.extend(letters.chunks(1));
    let expected = iovec.concat();
    assert_eq!(
        pwritev_full(fd.as_fd(), &iovec, 7),
        (expected.len() as u64, Ok(()))
    );
    let mut buf = vec![0; expected.len()];
    let file = File::from(fd);
    file.read_exact_at(&mut buf, 7).unwrap();
    assert_eq!(buf, expected);

    assert_eq!(pwrite_full(file.as_fd(), b"", 0), Ok(()));
    assert_eq!(pwrite_full(file.as_fd(), b"xyz", 5), Ok(()));
    file.read_exact_at(&mut buf[..3], 5).unwrap();
    assert_eq!(&buf[..3], b"xyz");
}

#[test]
fn reads_end_with_the_data() {
    let (r, w) = pipe();
    let mut buf = [0; 8];
    assert_eq!(loop_read(r.as_fd(), &mut buf, false), Err(Errno::EAGAIN));
    loop_write(w.as_fd(), "foobar").unwrap();
    // EAGAIN after some data is no failure.
    assert_eq!(loop_read(r.as_fd(), &mut buf, false), Ok(6));
    assert_eq!(&buf[..6], b"foobar");

    loop_write(w.as_fd(), "waldo").unwrap();
    assert_eq!(flush_fd(r.as_fd()), Ok(5));
    assert_eq!(flush_fd(r.as_fd()), Ok(0));

    loop_write(w.as_fd(), "quux").unwrap();
    assert_eq!(pipe_eof(r.as_fd()), Ok(false));
    drop(w);
    assert_eq!(loop_read_exact(r.as_fd(), &mut buf[..3], true), Ok(()));
    assert_eq!(
        loop_read_exact(r.as_fd(), &mut buf[..3], true),
        Err(Errno::EIO)
    );
    assert_eq!(pipe_eof(r.as_fd()), Ok(true));
}

#[test]
fn writes_wait_as_long_as_allowed() {
    let (r, w) = pipe();
    let much = vec![b'x'; 1 << 20];
    assert_eq!(loop_write(w.as_fd(), &much), Err(Errno::EAGAIN));
    assert_eq!(loop_write_full(w.as_fd(), &much, 1000), Err(Errno::ETIME));

    let reader = std::thread::spawn(move || {
        let mut buf = vec![0; 2 << 20];
        loop_read(r.as_fd(), &mut buf, true).unwrap()
    });
    loop_write_full(w.as_fd(), &much, USEC_INFINITY).unwrap();
    drop(w);
    assert!(reader.join().unwrap() > much.len());
}

#[test]
fn polling_reports_events_and_timeouts() {
    let (r, w) = pipe();
    assert_eq!(fd_wait_for_event(r.as_fd(), POLLIN, 0), Ok(0));
    assert_eq!(fd_wait_for_event(r.as_fd(), POLLIN, 1000), Ok(0));
    assert_eq!(
        fd_wait_for_event(w.as_fd(), POLLOUT, USEC_INFINITY),
        Ok(POLLOUT)
    );
    loop_write(w.as_fd(), "x").unwrap();
    assert_eq!(
        fd_wait_for_event(r.as_fd(), POLLIN, USEC_INFINITY),
        Ok(POLLIN)
    );

    assert_eq!(ppoll_usec(&mut [], 0), Ok(0));
    let mut closed = [libc::pollfd {
        fd: i32::MAX,
        events: POLLIN,
        revents: 0,
    }];
    assert_eq!(ppoll_usec(&mut closed, 0), Err(Errno::EBADF));
}

#[test]
fn poll_and_epoll_events_correspond() {
    let all = EVENTS
        .iter()
        .fold((0, 0), |(p, e), (a, b)| (p | *a as u32, e | *b as u32));
    assert_eq!(poll_events_to_epoll(all.0), all.1);
    assert_eq!(epoll_events_to_poll(all.1), all.0);
    assert_eq!(
        epoll_events_to_poll(libc::EPOLLET as u32 | libc::EPOLLIN as u32),
        POLLIN as u32
    );
}
