//! `src/shared/socket-forward.c`: shovels data between two sockets in both directions, from an event loop.

use std::cell::RefCell;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::rc::Rc;

use nix::fcntl::{FcntlArg, OFlag, SpliceFFlags, fcntl, splice};
use nix::sys::socket::{Shutdown, shutdown};
use nix::unistd::pipe2;
use sd_basic::errno::{errno_is_disconnect, errno_is_transient};
use sd_basic::{Errno, Result, log_debug_errno};
use sd_event::{Enabled, EventLoop, Handler, HasEventLoop, SourceId};

const SOCKET_FORWARD_BUFFER_SIZE: i32 = 256 * 1024;

/// Called once, with the first error there was, after both directions have ended.
pub type SocketForwardDone<M> = Rc<dyn Fn(&mut M, Result)>;

/// One direction. The data passes through a pipe, so that it never has to be copied to us.
struct SimplexForward {
    read_fd: Option<OwnedFd>,
    write_fd: Option<OwnedFd>,
    buffer: (OwnedFd, OwnedFd),
    buffer_full: usize,
    buffer_size: usize,
    read_event_source: Option<SourceId>,
    write_event_source: Option<SourceId>,
}

/// Moves what it can. `None` if there is nothing to do right now, 0 at the end, which a peer that is gone counts as.
fn splice_some(from: &OwnedFd, to: &OwnedFd, n: usize) -> Result<Option<usize>> {
    let flags = SpliceFFlags::SPLICE_F_MOVE | SpliceFFlags::SPLICE_F_NONBLOCK;
    match splice(from, None, to, None, n, flags) {
        Ok(z) => Ok(Some(z)),
        Err(e) if errno_is_disconnect(e) => Ok(Some(0)),
        Err(e) if errno_is_transient(e) => Ok(None),
        Err(e) => Err(log_debug_errno!(e, "Failed to splice")),
    }
}

fn socket_forward_create_pipes() -> Result<((OwnedFd, OwnedFd), usize)> {
    let buffer = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .map_err(|e| log_debug_errno!(e, "Failed to allocate pipe buffer"))?;
    let _ = fcntl(
        &buffer.0,
        FcntlArg::F_SETPIPE_SZ(SOCKET_FORWARD_BUFFER_SIZE),
    );
    let size = fcntl(&buffer.0, FcntlArg::F_GETPIPE_SZ)
        .map_err(|e| log_debug_errno!(e, "Failed to get pipe buffer size"))?;
    Ok((buffer, size.unsigned_abs() as usize))
}

impl SimplexForward {
    fn simplex_forward_shovel<M>(&mut self, event: &mut EventLoop<M>) -> Result {
        loop {
            let mut shoveled = false;

            if self.buffer_full < self.buffer_size
                && self.write_fd.is_some()
                && let Some(from) = &self.read_fd
            {
                match splice_some(from, &self.buffer.1, self.buffer_size - self.buffer_full)? {
                    Some(0) => {
                        event.drop_source(&mut self.read_event_source);
                        self.read_fd = None;
                    }
                    Some(z) => {
                        self.buffer_full += z;
                        shoveled = true;
                    }
                    None => {}
                }
            }

            if self.buffer_full > 0
                && let Some(to) = &self.write_fd
            {
                match splice_some(&self.buffer.0, to, self.buffer_full)? {
                    Some(0) => {
                        event.drop_source(&mut self.write_event_source);
                        self.write_fd = None;
                    }
                    Some(z) => {
                        self.buffer_full -= z;
                        shoveled = true;
                    }
                    None => {}
                }
            }

            if !shoveled {
                return Ok(());
            }
        }
    }

    fn simplex_forward_enable_event_sources<M>(&self, event: &mut EventLoop<M>) -> Result {
        let state = |on| if on { Enabled::OneShot } else { Enabled::Off };
        // The shovel drops the sources at the end of the data.
        if let Some(id) = self.read_event_source {
            event
                .set_enabled(id, state(self.buffer_full < self.buffer_size))
                .map_err(|e| log_debug_errno!(e, "Failed to update read event source"))?;
        }
        if let Some(id) = self.write_event_source {
            event
                .set_enabled(id, state(self.buffer_full > 0))
                .map_err(|e| log_debug_errno!(e, "Failed to update write event source"))?;
        }
        Ok(())
    }

    /// Returns true if this direction goes on.
    fn simplex_forward_traffic<M>(&mut self, event: &mut EventLoop<M>) -> Result<bool> {
        self.simplex_forward_shovel(event)?;
        if (self.read_fd.is_none() && self.buffer_full == 0) || self.write_fd.is_none() {
            return Ok(false);
        }
        self.simplex_forward_enable_event_sources(event)?;
        Ok(true)
    }

    fn remove_event_sources<M>(&mut self, event: &mut EventLoop<M>) {
        event.drop_source(&mut self.read_event_source);
        event.drop_source(&mut self.write_event_source);
    }
}

struct Inner<M> {
    /// From the server to the client, and back.
    directions: [SimplexForward; 2],
    on_done: SocketForwardDone<M>,
    first_error: Result,
    directions_done: u32,
}

impl<M> Inner<M> {
    fn socket_forward_direction_done(&mut self, i: usize, error: Result) {
        let fwd = &mut self.directions[i];
        // The other end has to learn that nothing more comes. A socket stays open, since the other direction may still
        // read from it, but closing is the only way to say so on a pipe.
        if let Some(fd) = &fwd.write_fd
            && let Err(e) = shutdown(fd.as_raw_fd(), Shutdown::Write)
        {
            if e == Errno::ENOTSOCK {
                fwd.write_fd = None;
            } else {
                log_debug_errno!(
                    e,
                    "Failed to shutdown write side of fd {}, ignoring",
                    fd.as_raw_fd()
                );
            }
        }
        if self.first_error.is_ok() {
            self.first_error = error;
        }
        self.directions_done += 1;
    }
}

/// Forwards in both directions until [`SocketForward::free`], which has to be called in the end.
pub struct SocketForward<M>(Rc<RefCell<Inner<M>>>);

impl<M: HasEventLoop + 'static> SocketForward<M> {
    fn traffic(sf: &Rc<RefCell<Inner<M>>>, m: &mut M, i: usize) {
        let mut inner = sf.borrow_mut();
        let fwd = &mut inner.directions[i];
        let r = match fwd.simplex_forward_traffic(m.event_loop()) {
            Ok(true) => return,
            r => r.map(drop),
        };
        fwd.remove_event_sources(m.event_loop());
        inner.socket_forward_direction_done(i, r);
        if inner.directions_done >= 2 {
            let (on_done, r) = (inner.on_done.clone(), inner.first_error);
            // The callback usually frees us.
            drop(inner);
            on_done(m, r);
        }
    }

    fn create_event_source(
        sf: &Rc<RefCell<Inner<M>>>,
        event: &mut EventLoop<M>,
        i: usize,
        fd: RawFd,
        events: i32,
    ) -> Result<SourceId> {
        let inner = Rc::downgrade(sf);
        let handler: Handler<M> = Rc::new(move |m, _, _| {
            if let Some(inner) = inner.upgrade() {
                Self::traffic(&inner, m, i);
            }
            Ok(())
        });
        match event.add_io(fd, events as u32, handler.clone()) {
            // A regular file cannot be polled, and is always ready.
            Err(Errno::EPERM) => event.add_defer(handler),
            r => r,
        }
    }

    fn create_event_sources(&self, event: &mut EventLoop<M>) -> Result {
        for i in 0..2 {
            let fds = {
                let fwd = &self.0.borrow().directions[i];
                (
                    fwd.read_fd.as_ref().map(AsRawFd::as_raw_fd),
                    fwd.write_fd.as_ref().map(AsRawFd::as_raw_fd),
                )
            };
            if let Some(fd) = fds.0 {
                let id = Self::create_event_source(&self.0, event, i, fd, libc::EPOLLIN)?;
                self.0.borrow_mut().directions[i].read_event_source = Some(id);
            }
            if let Some(fd) = fds.1 {
                let id = Self::create_event_source(&self.0, event, i, fd, libc::EPOLLOUT)?;
                self.0.borrow_mut().directions[i].write_event_source = Some(id);
            }
            self.0.borrow().directions[i].simplex_forward_enable_event_sources(event)?;
        }
        Ok(())
    }

    /// `socket_forward_new_pair()`: forwards what can be read from the first descriptor of each pair to the second one
    /// of the other. They have to be non-blocking.
    pub fn new_pair(
        event: &mut EventLoop<M>,
        server: (OwnedFd, OwnedFd),
        client: (OwnedFd, OwnedFd),
        on_done: SocketForwardDone<M>,
    ) -> Result<Self> {
        let simplex = |read_fd, write_fd| -> Result<SimplexForward> {
            let (buffer, buffer_size) = socket_forward_create_pipes()?;
            Ok(SimplexForward {
                read_fd: Some(read_fd),
                write_fd: Some(write_fd),
                buffer,
                buffer_full: 0,
                buffer_size,
                read_event_source: None,
                write_event_source: None,
            })
        };
        let sf = Self(Rc::new(RefCell::new(Inner {
            directions: [simplex(server.0, client.1)?, simplex(client.0, server.1)?],
            on_done,
            first_error: Ok(()),
            directions_done: 0,
        })));
        if let Err(e) = sf.create_event_sources(event) {
            sf.free(event);
            return Err(e);
        }
        Ok(sf)
    }

    /// `socket_forward_new()`
    pub fn new(
        event: &mut EventLoop<M>,
        server_fd: OwnedFd,
        client_fd: OwnedFd,
        on_done: SocketForwardDone<M>,
    ) -> Result<Self> {
        let dup = |fd: &OwnedFd| fd.try_clone().map_err(|e| sd_basic::errno::errno_of(&e));
        let server_write_fd = dup(&server_fd)?;
        let client_write_fd = dup(&client_fd)?;
        Self::new_pair(
            event,
            (server_fd, server_write_fd),
            (client_fd, client_write_fd),
            on_done,
        )
    }

    /// `socket_forward_free()`: stops, and closes the descriptors.
    pub fn free(self, event: &mut EventLoop<M>) {
        for fwd in &mut self.0.borrow_mut().directions {
            fwd.remove_event_sources(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::{Read, Write};

    use sd_basic::fd_util::fd_nonblock;
    use sd_basic::time::USEC_INFINITY;
    use std::os::fd::AsFd;

    use super::*;

    struct State {
        event: EventLoop<State>,
        done: Option<Result>,
    }

    impl HasEventLoop for State {
        fn event_loop(&mut self) -> &mut EventLoop<Self> {
            &mut self.event
        }
    }

    fn pair() -> (OwnedFd, OwnedFd) {
        nix::sys::socket::socketpair(
            nix::sys::socket::AddressFamily::Unix,
            nix::sys::socket::SockType::Stream,
            None,
            nix::sys::socket::SockFlag::SOCK_CLOEXEC,
        )
        .unwrap()
    }

    fn nonblock(fd: OwnedFd) -> OwnedFd {
        fd_nonblock(fd.as_fd(), true).unwrap();
        fd
    }

    fn state() -> State {
        State {
            event: EventLoop::new().unwrap(),
            done: None,
        }
    }

    fn run(m: &mut State) -> Result {
        while m.done.is_none() {
            sd_event::run(m, USEC_INFINITY).unwrap();
        }
        m.done.unwrap()
    }

    fn done() -> SocketForwardDone<State> {
        Rc::new(|m: &mut State, r| m.done = Some(r))
    }

    fn read_all(fd: OwnedFd) -> Vec<u8> {
        let mut v = Vec::new();
        File::from(fd).read_to_end(&mut v).unwrap();
        v
    }

    #[test]
    fn half_closed_connections_go_on() {
        let ((a, server), (client, b)) = (pair(), pair());
        let mut m = state();
        let sf =
            SocketForward::new(&mut m.event, nonblock(server), nonblock(client), done()).unwrap();

        // More than all the buffers on the way can take.
        let big: Vec<u8> = (0..3_000_000u32).map(|i| i as u8).collect();
        let expected = big.clone();
        let other = std::thread::spawn(move || {
            let mut a = File::from(a);
            a.write_all(&big).unwrap();
            shutdown(a.as_raw_fd(), Shutdown::Write).unwrap();
            read_all(a.into())
        });
        let echo = std::thread::spawn(move || {
            let received = read_all(b.try_clone().unwrap());
            File::from(b).write_all(b"answer").unwrap();
            received
        });
        assert_eq!(run(&mut m), Ok(()));
        sf.free(&mut m.event);
        assert_eq!(echo.join().unwrap(), expected);
        assert_eq!(other.join().unwrap(), b"answer");
    }

    #[test]
    fn regular_files_and_pipes() {
        let path = std::env::temp_dir().join(format!("test-socket-forward-{}", std::process::id()));
        std::fs::write(&path, "content").unwrap();
        let (input, empty) = (File::open(&path).unwrap(), pipe2(OFlag::O_CLOEXEC).unwrap());
        let (output, unused) = (
            pipe2(OFlag::O_CLOEXEC).unwrap(),
            pipe2(OFlag::O_CLOEXEC).unwrap(),
        );
        std::fs::remove_file(&path).unwrap();
        drop(empty.1);

        let mut m = state();
        let sf = SocketForward::new_pair(
            &mut m.event,
            (nonblock(input.into()), nonblock(unused.1)),
            (nonblock(empty.0), nonblock(output.1)),
            done(),
        )
        .unwrap();
        assert_eq!(run(&mut m), Ok(()));
        // The writing ends were closed, else reading would never end.
        assert_eq!(read_all(output.0), b"content");
        assert_eq!(read_all(unused.0), b"");
        sf.free(&mut m.event);
    }
}
