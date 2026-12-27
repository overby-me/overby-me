//! `src/shared/socket-forward.c`: shovels data between two pairs of descriptors, in both
//! directions, until both have ended.

use nix::fcntl::{FcntlArg, OFlag, SpliceFFlags, fcntl, splice};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::socket::{Shutdown, shutdown};
use nix::unistd::pipe2;
use sd_basic::errno::{errno_is_disconnect, errno_is_transient};
use sd_basic::{Errno, Result, log_debug_errno};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};

const BUFFER_SIZE: i32 = 256 * 1024;

struct Simplex {
    from: Option<OwnedFd>,
    to: Option<OwnedFd>,
    buffer: (OwnedFd, OwnedFd),
    size: usize,
    full: usize,
    done: bool,
}

enum Spliced {
    Some(usize),
    Nothing,
    End,
}

/// `splice()`, in which the end of the data and a peer that is gone are the same thing.
fn shovel(from: &OwnedFd, to: &OwnedFd, n: usize) -> Result<Spliced> {
    let flags = SpliceFFlags::SPLICE_F_MOVE | SpliceFFlags::SPLICE_F_NONBLOCK;
    match splice(from, None, to, None, n, flags) {
        Ok(0) => Ok(Spliced::End),
        Ok(n) => Ok(Spliced::Some(n)),
        Err(e) if errno_is_disconnect(e) => Ok(Spliced::End),
        Err(e) if errno_is_transient(e) => Ok(Spliced::Nothing),
        Err(e) => Err(log_debug_errno!(e, "Failed to splice")),
    }
}

impl Simplex {
    fn new(from: OwnedFd, to: OwnedFd) -> Result<Self> {
        let buffer = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)?;
        let _ = fcntl(&buffer.0, FcntlArg::F_SETPIPE_SZ(BUFFER_SIZE));
        let size = fcntl(&buffer.0, FcntlArg::F_GETPIPE_SZ)?;
        Ok(Simplex {
            from: Some(from),
            to: Some(to),
            buffer,
            size: size.unsigned_abs() as usize,
            full: 0,
            done: false,
        })
    }

    fn run(&mut self) -> Result {
        loop {
            let mut shoveled = false;
            if self.full < self.size
                && self.to.is_some()
                && let Some(from) = &self.from
            {
                match shovel(from, &self.buffer.1, self.size - self.full)? {
                    Spliced::Some(n) => {
                        self.full += n;
                        shoveled = true;
                    }
                    Spliced::Nothing => {}
                    Spliced::End => self.from = None,
                }
            }
            if self.full > 0
                && let Some(to) = &self.to
            {
                match shovel(&self.buffer.0, to, self.full)? {
                    Spliced::Some(n) => {
                        self.full -= n;
                        shoveled = true;
                    }
                    Spliced::Nothing => {}
                    Spliced::End => self.to = None,
                }
            }
            if !shoveled {
                return Ok(());
            }
        }
    }

    /// Forwards what there is, and tells the receiver if that was the last of it.
    fn traffic(&mut self) -> Result {
        let r = self.run();
        self.done = r.is_err() || self.to.is_none() || (self.from.is_none() && self.full == 0);
        if self.done
            && let Some(to) = &self.to
            // A socket stays open, since the other direction may still read from it.
            && shutdown(to.as_raw_fd(), Shutdown::Write) == Err(Errno::ENOTSOCK)
        {
            self.to = None;
        }
        r
    }

    fn poll_fds(&self) -> impl Iterator<Item = PollFd<'_>> {
        let from = self
            .from
            .as_ref()
            .filter(|_| self.full < self.size)
            .map(|fd| PollFd::new(fd.as_fd(), PollFlags::POLLIN));
        let to = self
            .to
            .as_ref()
            .filter(|_| self.full > 0)
            .map(|fd| PollFd::new(fd.as_fd(), PollFlags::POLLOUT));
        from.into_iter().chain(to).filter(|_| !self.done)
    }
}

/// Forwards what can be read from the first descriptor of each pair to the second one of the
/// other. All have to be in non-blocking mode. Returns the first error there was, but only after
/// the other direction has ended as well.
pub fn socket_forward(server: (OwnedFd, OwnedFd), client: (OwnedFd, OwnedFd)) -> Result {
    let mut forwards = [
        Simplex::new(server.0, client.1)?,
        Simplex::new(client.0, server.1)?,
    ];
    let mut result = Ok(());
    loop {
        for f in forwards.iter_mut().filter(|f| !f.done) {
            result = result.and(f.traffic());
        }
        if forwards.iter().all(|f| f.done) {
            return result;
        }
        // Regular files are always ready for poll(), so they need no special case here.
        let mut fds: Vec<PollFd<'_>> = forwards.iter().flat_map(Simplex::poll_fds).collect();
        match poll(&mut fds, PollTimeout::NONE) {
            Ok(_) | Err(Errno::EINTR) => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::{Read, Write};

    #[test]
    fn forwards_both_ways_until_the_end() {
        let pair = || {
            nix::sys::socket::socketpair(
                nix::sys::socket::AddressFamily::Unix,
                nix::sys::socket::SockType::Stream,
                None,
                nix::sys::socket::SockFlag::SOCK_CLOEXEC,
            )
            .unwrap()
        };
        let both = |fd: OwnedFd| {
            fcntl(&fd, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).unwrap();
            let copy = fd.try_clone().unwrap();
            (fd, copy)
        };
        let ((a, server), (client, b)) = (pair(), pair());
        let forwarder = std::thread::spawn(move || socket_forward(both(server), both(client)));

        let big = "x".repeat(1_000_000);
        let (to_client, to_server) = (big.clone(), "back".to_owned());
        let write = |fd: &OwnedFd, text: String| {
            let mut f = File::from(fd.try_clone().unwrap());
            std::thread::spawn(move || {
                f.write_all(text.as_bytes()).unwrap();
                shutdown(f.as_raw_fd(), Shutdown::Write).unwrap();
            })
        };
        let threads = [write(&a, to_client), write(&b, to_server)];
        let read = |fd: OwnedFd| {
            let mut s = String::new();
            File::from(fd).read_to_string(&mut s).unwrap();
            s
        };
        assert_eq!(read(b), big);
        assert_eq!(read(a), "back");
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(forwarder.join().unwrap(), Ok(()));
    }
}
