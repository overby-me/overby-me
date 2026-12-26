use crate::time::{
    USEC_INFINITY, Usec, now, timespec_store, timestamp_is_set, usec_add, usec_sub_unsigned,
};
use crate::{Errno, Result, errno};
use libc::{POLLIN, POLLOUT};
use std::io::IoSlice;
use std::os::fd::{AsRawFd, BorrowedFd};

/// Reads until the descriptor has nothing more, returning how much was thrown away. Should be
/// non-blocking: IP sockets may poll readable without having data.
pub fn flush_fd(fd: BorrowedFd) -> Result<usize> {
    let mut count = 0;
    let mut buf = [0u8; 2048];
    loop {
        match fd_wait_for_event(fd, POLLIN, 0) {
            Err(Errno::EINTR) => continue,
            Ok(0) => return Ok(count),
            r => r?,
        };
        match nix::unistd::read(fd, &mut buf) {
            Err(Errno::EINTR) => continue,
            Err(Errno::EAGAIN) | Ok(0) => return Ok(count),
            Err(e) => return Err(e),
            Ok(n) => count += n,
        }
    }
}

/// Fills the buffer as far as possible. A failure after some data is not reported.
pub fn loop_read(fd: BorrowedFd, buf: &mut [u8], do_poll: bool) -> Result<usize> {
    let mut n = 0;
    // An empty buffer still gets one read(), to validate the operation.
    loop {
        match nix::unistd::read(fd, &mut buf[n..]) {
            Err(Errno::EINTR) => continue,
            Err(Errno::EAGAIN) if do_poll => {
                let _ = fd_wait_for_event(fd, POLLIN, USEC_INFINITY);
                continue;
            }
            Err(e) => return if n > 0 { Ok(n) } else { Err(e) },
            Ok(0) => return Ok(n),
            Ok(k) => n += k,
        }
        if n >= buf.len() {
            return Ok(n);
        }
    }
}

/// `EIO` if there is less data.
pub fn loop_read_exact(fd: BorrowedFd, buf: &mut [u8], do_poll: bool) -> Result {
    if loop_read(fd, buf, do_poll)? == buf.len() {
        Ok(())
    } else {
        Err(Errno::EIO)
    }
}

/// With a timeout of 0 a full descriptor is `EAGAIN`, otherwise `ETIME` once it has passed.
pub fn loop_write_full(fd: BorrowedFd, mut buf: &[u8], timeout: Usec) -> Result {
    let end = if timestamp_is_set(timeout) {
        usec_add(now(libc::CLOCK_MONOTONIC), timeout)
    } else {
        USEC_INFINITY
    };
    loop {
        match nix::unistd::write(fd, buf) {
            Ok(0) if !buf.is_empty() => return Err(Errno::EIO),
            Ok(k) => {
                buf = &buf[k..];
                if buf.is_empty() {
                    return Ok(());
                }
            }
            Err(Errno::EINTR) => {}
            Err(Errno::EAGAIN) if timeout == USEC_INFINITY => {
                let _ = fd_wait_for_event(fd, POLLOUT, USEC_INFINITY);
            }
            Err(Errno::EAGAIN) if timeout != 0 => {
                let t = now(libc::CLOCK_MONOTONIC);
                if t >= end {
                    return Err(Errno::ETIME);
                }
                match fd_wait_for_event(fd, POLLOUT, usec_sub_unsigned(end, t)) {
                    Ok(0) => return Err(Errno::ETIME),
                    Err(e) if !errno::errno_is_transient(e) => return Err(e),
                    _ => {}
                }
            }
            Err(e) => return Err(e),
        }
    }
}

pub fn loop_write(fd: BorrowedFd, buf: impl AsRef<[u8]>) -> Result {
    loop_write_full(fd, buf.as_ref(), 0)
}

/// Writes everything at the offset, returning how much was written and the error, if any.
pub fn pwritev_full(fd: BorrowedFd, iovec: &[&[u8]], offset: u64) -> (u64, Result) {
    let mut written = 0;
    let mut slices: Vec<IoSlice> = iovec
        .iter()
        .filter(|b| !b.is_empty())
        .map(|b| IoSlice::new(b))
        .collect();
    let mut rest = slices.as_mut_slice();
    while !rest.is_empty() {
        let n = rest.len().min(libc::UIO_MAXIOV as usize);
        match nix::sys::uio::pwritev(fd, &rest[..n], (offset + written) as libc::off_t) {
            Err(Errno::EINTR) => {}
            Err(e) => return (written, Err(e)),
            Ok(0) => return (written, Err(Errno::EIO)),
            Ok(k) => {
                written += k as u64;
                IoSlice::advance_slices(&mut rest, k);
            }
        }
    }
    (written, Ok(()))
}

pub fn pwrite_full(fd: BorrowedFd, buf: &[u8], offset: u64) -> Result {
    pwritev_full(fd, &[buf], offset).1
}

/// Whether the other end of the pipe is gone and everything was read.
pub fn pipe_eof(fd: BorrowedFd) -> Result<bool> {
    Ok(fd_wait_for_event(fd, POLLIN, 0)? & libc::POLLHUP != 0)
}

/// ppoll() that reports a closed descriptor as `EBADF`. `EINTR` is returned like any error and
/// usually a reason to try again.
pub fn ppoll_usec_full(
    fds: &mut [libc::pollfd],
    timeout: Usec,
    ss: Option<&libc::sigset_t>,
) -> Result<usize> {
    if fds.is_empty() && timeout == 0 {
        return Ok(0);
    }
    let ts = timespec_store(timeout);
    let ts = if timeout == USEC_INFINITY {
        std::ptr::null()
    } else {
        &raw const ts
    };
    // SAFETY: all pointers refer to live objects or are NULL.
    let r = Errno::result(unsafe {
        libc::ppoll(
            fds.as_mut_ptr(),
            fds.len() as libc::nfds_t,
            ts,
            ss.map_or(std::ptr::null(), |s| s),
        )
    })?;
    if fds.iter().any(|fd| fd.revents & libc::POLLNVAL != 0) {
        return Err(Errno::EBADF);
    }
    Ok(r as usize)
}

pub fn ppoll_usec(fds: &mut [libc::pollfd], timeout: Usec) -> Result<usize> {
    ppoll_usec_full(fds, timeout, None)
}

/// The events that occurred, 0 after the timeout. Callers almost always want to handle `EINTR`.
pub fn fd_wait_for_event(
    fd: BorrowedFd,
    event: libc::c_short,
    timeout: Usec,
) -> Result<libc::c_short> {
    let mut pollfd = [libc::pollfd {
        fd: fd.as_raw_fd(),
        events: event,
        revents: 0,
    }];
    let n = ppoll_usec(&mut pollfd, timeout)?;
    Ok(if n == 0 { 0 } else { pollfd[0].revents })
}

/// Writes, leaving holes for runs of NUL bytes that are longer than `run_length` or at either end.
pub fn sparse_write(fd: BorrowedFd, p: &[u8], run_length: usize) -> Result<usize> {
    let write = |b: &[u8]| -> Result {
        if b.is_empty() {
            return Ok(());
        }
        if nix::unistd::write(fd, b)? == b.len() {
            Ok(())
        } else {
            Err(Errno::EIO)
        }
    };
    let mut q = 0;
    let mut w = 0;
    while q < p.len() {
        let n = p[q..].iter().take_while(|b| **b == 0).count();
        if n > 0 && (n > run_length || q == 0 || q + n >= p.len()) {
            write(&p[w..q])?;
            nix::unistd::lseek(fd, n as libc::off_t, nix::unistd::Whence::SeekCur)?;
            q += n;
            w = q;
        } else {
            q += n.max(1);
        }
    }
    write(&p[w..q])?;
    Ok(q)
}

const EVENTS: [(i32, i32); 6] = [
    (POLLIN as i32, libc::EPOLLIN),
    (POLLOUT as i32, libc::EPOLLOUT),
    (libc::POLLPRI as i32, libc::EPOLLPRI),
    (libc::POLLERR as i32, libc::EPOLLERR),
    (libc::POLLHUP as i32, libc::EPOLLHUP),
    (libc::POLLRDHUP as i32, libc::EPOLLRDHUP),
];

pub fn poll_events_to_epoll(events: u32) -> u32 {
    EVENTS
        .iter()
        .filter(|(p, _)| events & *p as u32 != 0)
        .fold(0, |v, (_, e)| v | *e as u32)
}

pub fn epoll_events_to_poll(events: u32) -> u32 {
    EVENTS
        .iter()
        .filter(|(_, e)| events & *e as u32 != 0)
        .fold(0, |v, (p, _)| v | *p as u32)
}

#[cfg(test)]
#[path = "tests/io_util.rs"]
mod tests;
