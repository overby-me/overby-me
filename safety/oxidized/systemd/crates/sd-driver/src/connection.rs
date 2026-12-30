//! What goes through may be a PIN or a key, so all of it is erased.

use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::socket::{MsgFlags, recv, send};
use sd_basic::memory_util::Erased;
use sd_basic::pidfd_util::{pidfd_open, pidfd_send_signal};
use sd_basic::{log_debug, log_warning};

/// How long a program may take to end once nobody talks to it any more
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

/// Memory is only taken for what has arrived, whatever size the other side claims.
const FIRST_READ: usize = 64 * 1024;

/// When to give up
#[derive(Clone, Copy, Debug)]
pub struct Limit(Option<Instant>);

impl Limit {
    pub const NONE: Self = Self(None);

    pub fn after(d: Duration) -> Self {
        Self(Instant::now().checked_add(d))
    }

    fn timeout(self) -> Result<PollTimeout> {
        let Some(end) = self.0 else {
            return Ok(PollTimeout::NONE);
        };
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        // Rounded up, or the last millisecond would be spent without a pause.
        let ms = left.as_micros().div_ceil(1000);
        Ok(PollTimeout::try_from(ms).unwrap_or(PollTimeout::MAX))
    }
}

/// Fails if nothing of that happens within the time.
fn wait(fd: BorrowedFd<'_>, what: PollFlags, limit: Limit) -> Result<()> {
    loop {
        match poll(&mut [PollFd::new(fd, what)], limit.timeout()?) {
            Ok(0) | Err(Errno::EINTR) => {}
            Ok(_) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
}

/// What happens to a program that does not end by itself
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// `rpc_exec_wait_or_terminate()` of p11-kit: it is asked to, and may take its time.
    Terminate,
    /// It is gone, without having a say in it.
    Kill,
}

struct Process {
    child: Child,
    pidfd: OwnedFd,
    ending: Ending,
    /// In a child of ours it is not ours to end.
    parent: u32,
    /// Whether that was us, and has been said already.
    killed: bool,
}

impl Process {
    /// By the descriptor: a program of others that has our plugin may have waited for all of its children, and the number is somebody else's.
    fn signal(&self, signal: i32) {
        let _ = pidfd_send_signal(self.pidfd.as_fd(), signal, None, 0);
    }

    fn end(mut self) {
        if self.parent != std::process::id() {
            return;
        }
        let id = self.child.id();
        if wait(
            self.pidfd.as_fd(),
            PollFlags::POLLIN,
            Limit::after(STOP_TIMEOUT),
        )
        .is_err()
        {
            log_debug!("process {id} did not exit, terminating");
            self.signal(match self.ending {
                Ending::Terminate => libc::SIGTERM,
                Ending::Kill => libc::SIGKILL,
            });
        }
        match self.child.wait() {
            Ok(s) if s.success() => {}
            Ok(s) => match s.signal() {
                Some(n) if self.ending == Ending::Kill && !self.killed => {
                    log_warning!("A driver in process {id} was terminated by signal {n}.");
                }
                Some(n) => log_debug!("process {id} was terminated with signal {n}"),
                None => log_debug!("process {id} failed: {s}"),
            },
            Err(e) => log_debug!("failed to wait for executed child: {id}: {e}"),
        }
    }
}

/// A program at the other end of a socket. After an error it has to be closed, since nobody knows where a message starts then.
pub struct Connection {
    socket: Option<OwnedFd>,
    process: Option<Process>,
}

impl From<OwnedFd> for Connection {
    fn from(socket: OwnedFd) -> Self {
        Self {
            socket: Some(socket),
            process: None,
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.socket = None;
        if let Some(process) = self.process.take() {
            process.end();
        }
    }
}

impl Connection {
    /// `rpc_exec_connect()`: one socket is standard input and output of the program, and nothing else of ours is there for it.
    pub fn execute(mut command: Command, ending: Ending) -> Result<Self> {
        let (ours, theirs) = UnixStream::pair()?;
        let again = theirs.try_clone()?;
        command
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::from(OwnedFd::from(again)));
        // Failing on old kernels is no reason to stop.
        let close_others = || {
            // SAFETY: the call only marks descriptors, of which this process has a copy of its own.
            unsafe {
                libc::syscall(
                    libc::SYS_close_range,
                    3,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                )
            };
            Ok(())
        };
        // SAFETY: the function only makes a system call.
        unsafe { command.pre_exec(close_others) };
        let mut child = command.spawn()?;
        // Nobody has waited for it, so the number is still its own.
        let pidfd = match pidfd_open(child.id().cast_signed(), 0) {
            Ok(fd) => fd,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::from_raw_os_error(e as i32));
            }
        };
        Ok(Self {
            socket: Some(ours.into()),
            process: Some(Process {
                child,
                pidfd,
                ending,
                parent: std::process::id(),
                killed: false,
            }),
        })
    }

    fn socket(&self) -> Result<&OwnedFd> {
        self.socket
            .as_ref()
            .ok_or_else(|| ErrorKind::NotConnected.into())
    }

    pub fn is_open(&self) -> bool {
        self.socket.as_ref().is_some_and(|s| {
            // Hanging up is reported without asking for it.
            let mut fds = [PollFd::new(s.as_fd(), PollFlags::empty())];
            matches!(poll(&mut fds, PollTimeout::ZERO), Ok(0))
        })
    }

    /// Nobody can talk to the other side after this. A driver that has not answered in time will not end by itself either.
    pub fn close(&mut self) {
        self.socket = None;
        if let Some(p) = &mut self.process
            && p.ending == Ending::Kill
            && p.parent == std::process::id()
        {
            // One that is gone by itself is not hit any more, and says why it is.
            p.killed = wait(
                p.pidfd.as_fd(),
                PollFlags::POLLIN,
                Limit::after(Duration::ZERO),
            )
            .is_err();
            p.signal(libc::SIGKILL);
        }
    }

    pub fn write(&self, mut data: &[u8], limit: Limit) -> Result<()> {
        let socket = self.socket()?;
        let flags = MsgFlags::MSG_NOSIGNAL | MsgFlags::MSG_DONTWAIT;
        while !data.is_empty() {
            match send(socket.as_raw_fd(), data, flags) {
                Ok(n) => data = &data[n..],
                Err(Errno::EINTR) => {}
                Err(Errno::EAGAIN) => wait(socket.as_fd(), PollFlags::POLLOUT, limit)?,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// `None` if the other side has hung up instead of sending anything.
    pub fn read_or_end(&self, n: usize, limit: Limit) -> Result<Option<Erased>> {
        let socket = self.socket()?;
        let mut data = Erased::from(vec![0; n.min(FIRST_READ)]);
        let mut have = 0;
        while have < n {
            if have == data.len() {
                let mut more = vec![0; n.min(2 * have)];
                more[..have].copy_from_slice(&data);
                data = Erased::from(more);
            }
            match recv(
                socket.as_raw_fd(),
                &mut data[have..],
                MsgFlags::MSG_DONTWAIT,
            ) {
                Ok(0) if have == 0 => return Ok(None),
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(n) => have += n,
                Err(Errno::EINTR) => {}
                Err(Errno::EAGAIN) => wait(socket.as_fd(), PollFlags::POLLIN, limit)?,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(Some(data))
    }

    pub fn read(&self, n: usize, limit: Limit) -> Result<Erased> {
        self.read_or_end(n, limit)?
            .ok_or_else(|| ErrorKind::UnexpectedEof.into())
    }
}

#[cfg(test)]
#[path = "tests/connection.rs"]
mod tests;
