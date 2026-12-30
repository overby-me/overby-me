//! Moves JSON messages over a pair of descriptors: buffers, framing, descriptor passing, peer
//! credentials and the timeout for replies. What the messages mean is up to `sd_varlink.rs`.

use crate::json::{self, FormatFlags, ParseFlags, Value};
use crate::socket_util::{self, UCred, getpeercred, recv_with_fds, send_with_fds};
use nix::poll::{PollFd, PollFlags, ppoll};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socket};
use nix::sys::time::TimeSpec;
use sd_basic::errno::{errno_is_disconnect, errno_is_not_supported, errno_is_transient};
use sd_basic::fd_util::{AT_FDCWD, fd_dup, fd_move_above_stdio, fd_nonblock};
use sd_basic::log::{LOG_DEBUG, log_enabled};
use sd_basic::socket_address::{connect, sockaddr_un_set_path};
use sd_basic::socket_util::{connect_unix_path, getpeerpidfd, socket_get_family};
use sd_basic::time::{USEC_INFINITY, Usec, now, usec_add, usec_sub_unsigned};
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use std::collections::VecDeque;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};

const BUFFER_MAX: usize = 16 * 1024 * 1024;
const READ_SIZE: usize = 64 * 1024;
const QUEUE_MAX: usize = 64 * 1024;

/// What the user of the stream is doing, which decides what to poll for and when to give up.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Waits for a reply, with the timeout in force.
    AwaitingReply,
    /// Waits for the next message, for as long as it takes.
    Reading,
    IdleClient,
    /// Has a message to send, but not yet.
    PendingOutput,
    Other,
}

impl Phase {
    fn is_reading(self) -> bool {
        matches!(self, Phase::Reading | Phase::AwaitingReply)
    }
}

enum Fds {
    None,
    Same(OwnedFd),
    Pair { input: OwnedFd, output: OwnedFd },
}

impl Fds {
    fn input(&self) -> Option<BorrowedFd<'_>> {
        match self {
            Fds::None => None,
            Fds::Same(fd) | Fds::Pair { input: fd, .. } => Some(fd.as_fd()),
        }
    }

    fn output(&self) -> Option<BorrowedFd<'_>> {
        match self {
            Fds::None => None,
            Fds::Same(fd) | Fds::Pair { output: fd, .. } => Some(fd.as_fd()),
        }
    }

    fn single(&self) -> Option<BorrowedFd<'_>> {
        match self {
            Fds::Same(fd) => Some(fd.as_fd()),
            _ => None,
        }
    }
}

/// A message that waits because of the descriptors that go with it, or with one before it.
struct QueueItem {
    data: Value,
    sensitive: bool,
    fds: Vec<OwnedFd>,
}

/// Bytes that are overwritten before the memory is given back, once they are `sensitive`.
#[derive(Default)]
struct Buffer {
    data: Vec<u8>,
    /// Bytes before this were consumed already.
    index: usize,
    /// How many bytes after `index` are in use.
    size: usize,
    sensitive: bool,
}

impl Buffer {
    fn used(&self) -> &[u8] {
        &self.data[self.index..self.index + self.size]
    }

    fn consume(&mut self, n: usize) {
        if self.sensitive {
            erase(&mut self.data[self.index..self.index + n]);
        }
        self.size -= n;
        self.index = if self.size == 0 { 0 } else { self.index + n };
    }

    /// Moves to memory of `capacity` bytes, with the bytes in use at the start of it.
    fn reallocate(&mut self, capacity: usize) {
        let mut data = vec![0; capacity];
        data[..self.size].copy_from_slice(self.used());
        if self.sensitive {
            erase(&mut self.data);
        }
        self.data = data;
        self.index = 0;
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if self.sensitive {
            erase(&mut self.data);
        }
    }
}

fn erase(p: &mut [u8]) {
    // SAFETY: the pointer and the length are those of a slice.
    unsafe { libc::explicit_bzero(p.as_mut_ptr().cast(), p.len()) };
}

pub struct JsonStream {
    description: Option<String>,
    /// What ends a message.
    delimiter: &'static [u8],
    fds: Fds,
    /// The input is no socket, so `read()` has to do instead of `recv()`.
    prefer_read: bool,
    prefer_write: bool,
    input_socket_type: libc::c_int,

    /// A `connect()` is going on in the background. Writes fail with `ENOTCONN` until it is
    /// done, which is not to be mistaken for the peer being gone.
    connecting: bool,
    got_pollhup: bool,
    read_disconnected: bool,
    write_disconnected: bool,

    /// Never read past the end of a message, because what follows may be another protocol.
    pub bounded_reads: bool,
    pub input_sensitive: bool,
    allow_fd_passing_input: bool,
    allow_fd_passing_output: bool,

    timeout: Usec,
    last_activity: Usec,

    input: Buffer,
    /// How many bytes at the end of the input were not searched for the end of a message yet.
    input_unscanned: usize,
    pub input_fds: Vec<Option<OwnedFd>>,

    output: Buffer,
    /// Go with the first byte of the output buffer.
    output_fds: Vec<OwnedFd>,
    output_queue: VecDeque<QueueItem>,

    ucred: Option<UCred>,
    peer_pidfd: Option<OwnedFd>,
}

impl JsonStream {
    pub fn new(timeout: Usec) -> Self {
        JsonStream {
            description: None,
            delimiter: b"\0",
            fds: Fds::None,
            prefer_read: false,
            prefer_write: false,
            input_socket_type: 0,
            connecting: false,
            got_pollhup: false,
            read_disconnected: false,
            write_disconnected: false,
            bounded_reads: false,
            input_sensitive: false,
            allow_fd_passing_input: false,
            allow_fd_passing_output: false,
            timeout,
            last_activity: USEC_INFINITY,
            input: Buffer::default(),
            input_unscanned: 0,
            input_fds: Vec::new(),
            output: Buffer::default(),
            output_fds: Vec::new(),
            output_queue: VecDeque::new(),
            ucred: None,
            peer_pidfd: None,
        }
    }

    /// For protocols other than Varlink, which ends its messages with a NUL byte.
    pub fn with_delimiter(mut self, delimiter: &'static [u8]) -> Self {
        self.delimiter = delimiter;
        self
    }

    pub fn description(&self) -> &str {
        self.description.as_deref().unwrap_or("varlink")
    }

    /// The same for messages about the stream as such.
    fn name(&self) -> &str {
        self.description.as_deref().unwrap_or("json-stream")
    }

    pub fn set_description(&mut self, description: String) {
        self.description = Some(description);
    }

    /// Closes everything. The description stays, for messages about what happens afterwards.
    pub fn clear(&mut self) {
        self.fds = Fds::None;
        self.input_fds.clear();
        self.input = Buffer::default();
        self.input_unscanned = 0;
        self.output = Buffer::default();
        self.output_fds.clear();
        self.output_queue.clear();
        self.peer_pidfd = None;
        self.ucred = None;
    }

    pub fn input_fd(&self) -> Option<RawFd> {
        self.fds.input().map(|fd| fd.as_raw_fd())
    }

    pub fn output_fd(&self) -> Option<RawFd> {
        self.fds.output().map(|fd| fd.as_raw_fd())
    }

    /// The descriptor of a connection that has only one, i.e. a socket.
    pub fn single_fd(&self) -> Option<RawFd> {
        self.fds.single().map(|fd| fd.as_raw_fd())
    }

    pub fn connect_address(&mut self, address: &str) -> Result {
        let fd = socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
            None,
        )?;
        let fd = fd_move_above_stdio(fd);

        let r = match sockaddr_un_set_path(address) {
            Ok(a) => connect(fd.as_fd(), &a),
            Err(Errno::ENAMETOOLONG) => connect_unix_path(fd.as_fd(), AT_FDCWD, address),
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "{}: Failed to set socket address '{address}'",
                    self.name()
                ));
            }
        };
        match r {
            Ok(()) => {}
            Err(Errno::EAGAIN | Errno::EINPROGRESS) => self.connecting = true,
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "{}: Failed to connect to {address}",
                    self.name()
                ));
            }
        }
        self.attach_fd(fd)
    }

    /// Takes over a connected socket, or anything else that is one descriptor for both ways.
    pub fn attach_fd(&mut self, fd: OwnedFd) -> Result {
        let raw = fd.as_raw_fd();
        self.prefer_read = !is_socket(fd.as_fd())?;
        self.prefer_write = self.prefer_read;
        self.input_socket_type = if self.prefer_read {
            0
        } else {
            socket_util::socket_type(raw)?
        };
        self.fds = Fds::Same(fd);
        Ok(())
    }

    pub fn attach_fd_pair(&mut self, input: OwnedFd, output: OwnedFd) -> Result {
        self.prefer_read = !is_socket(input.as_fd())?;
        self.prefer_write = !is_socket(output.as_fd())?;
        self.input_socket_type = if self.prefer_read {
            0
        } else {
            socket_util::socket_type(input.as_raw_fd())?
        };
        self.fds = Fds::Pair { input, output };
        Ok(())
    }

    /// Hands out the descriptors, two of them in any case, in blocking mode.
    pub fn take_fds(&mut self) -> Result<(OwnedFd, OwnedFd)> {
        let (input, output) = match std::mem::replace(&mut self.fds, Fds::None) {
            Fds::None => return Err(Errno::EBADF),
            Fds::Same(fd) => {
                let copy = fd_dup(fd.as_fd()).inspect_err(|e| {
                    log_debug_errno!(e, "{}: Failed to dup upgraded connection fd", self.name());
                })?;
                (fd, copy)
            }
            Fds::Pair { input, output } => (input, output),
        };
        for fd in [&output, &input] {
            fd_nonblock(fd.as_fd(), false).inspect_err(|e| {
                log_debug_errno!(
                    e,
                    "{}: Failed to set upgraded fd to blocking mode",
                    self.name()
                );
            })?;
        }
        Ok((input, output))
    }

    pub fn has_buffered_input(&self) -> bool {
        self.input.size > 0
    }

    /// Whether there is anything left to write, `ECONNRESET` if there is but nobody to read it.
    pub fn has_buffered_output(&self) -> Result<bool> {
        if self.output.size == 0 && self.output_queue.is_empty() {
            return Ok(false);
        }
        if self.write_disconnected {
            return Err(Errno::ECONNRESET);
        }
        Ok(true)
    }

    /// Errs on the side of staying around, so that a connection closed on one side can still
    /// flush what is left, and messages in the buffers are seen before all is torn down.
    pub fn should_disconnect(&self, phase: Phase) -> bool {
        if self.connecting {
            return false;
        }
        if self.output.size > 0 && !self.write_disconnected {
            return false;
        }
        if self.read_disconnected && self.write_disconnected {
            return true;
        }
        if phase.is_reading() && self.read_disconnected {
            return true;
        }
        // Without having written anything the POLLHUP is the only hint of a peer that is gone.
        if phase == Phase::IdleClient && (self.write_disconnected || self.got_pollhup) {
            return true;
        }
        phase == Phase::PendingOutput && self.got_pollhup
    }

    pub fn events(&self, phase: Phase) -> PollFlags {
        if self.connecting {
            return PollFlags::POLLOUT;
        }
        let mut events = PollFlags::empty();
        if phase.is_reading() && !self.read_disconnected && self.input_unscanned == 0 {
            events |= PollFlags::POLLIN;
        }
        if !self.write_disconnected && (self.output.size > 0 || !self.output_queue.is_empty()) {
            events |= PollFlags::POLLOUT;
        }
        events
    }

    pub fn handle_revents(&mut self, revents: PollFlags) {
        if self.connecting {
            // Whether it worked is what the next read or write will tell.
            if revents.intersects(PollFlags::POLLOUT | PollFlags::POLLHUP) {
                log_debug!("{}: Asynchronous connection completed.", self.name());
                self.connecting = false;
            }
            return;
        }
        if revents.contains(PollFlags::POLLHUP) {
            log_debug!("{}: Got POLLHUP from socket.", self.name());
            self.got_pollhup = true;
        }
    }

    /// Waits until there is something to do. `false` if the timeout elapsed first.
    pub fn wait(&mut self, phase: Phase, mut timeout: Usec) -> Result<bool> {
        let deadline = self.deadline(phase);
        if deadline != USEC_INFINITY {
            timeout = timeout.min(usec_sub_unsigned(deadline, now(libc::CLOCK_MONOTONIC)));
        }
        self.wait_events(self.events(phase), timeout)
    }

    fn wait_events(&mut self, events: PollFlags, timeout: Usec) -> Result<bool> {
        let mut fds = match &self.fds {
            Fds::None => return Err(Errno::EBADF),
            Fds::Same(fd) => vec![PollFd::new(fd.as_fd(), events)],
            Fds::Pair { input, output } => vec![
                PollFd::new(input.as_fd(), events & PollFlags::POLLIN),
                PollFd::new(output.as_fd(), events & PollFlags::POLLOUT),
            ],
        };
        let timeout = (timeout != USEC_INFINITY).then(|| {
            TimeSpec::new(
                (timeout / 1_000_000) as i64,
                (timeout % 1_000_000 * 1000) as i64,
            )
        });
        match ppoll(&mut fds, timeout, None) {
            Ok(0) => return Ok(false),
            Ok(_) => {}
            // Not a timeout, and the caller gets a chance to look at whatever the signal was.
            Err(Errno::EINTR) => return Ok(true),
            Err(e) => return Err(e),
        }
        let revents = fds
            .iter()
            .filter_map(PollFd::revents)
            .fold(PollFlags::empty(), |a, b| a | b);
        if revents.contains(PollFlags::POLLNVAL) {
            return Err(Errno::EBADF);
        }
        self.handle_revents(revents);
        Ok(true)
    }

    /// Blocks until everything is written.
    pub fn flush(&mut self) -> Result<bool> {
        let mut did_something = false;
        while self.has_buffered_output()? {
            if self.write()? {
                did_something = true;
                continue;
            }
            self.wait_events(PollFlags::POLLOUT, USEC_INFINITY)
                .inspect_err(|e| {
                    log_debug_errno!(e, "{}: Poll failed on fd", self.name());
                })?;
        }
        Ok(did_something)
    }

    /// When to stop waiting for a reply, on `CLOCK_MONOTONIC`.
    pub fn deadline(&self, phase: Phase) -> Usec {
        if phase != Phase::AwaitingReply {
            return USEC_INFINITY;
        }
        usec_add(self.last_activity, self.timeout)
    }

    pub fn set_timeout(&mut self, timeout: Usec) {
        self.timeout = timeout;
    }

    pub fn mark_activity(&mut self) {
        self.last_activity = now(libc::CLOCK_MONOTONIC);
    }

    pub fn set_peer_ucred(&mut self, ucred: UCred) {
        self.ucred = Some(ucred);
    }

    pub fn peer_ucred(&mut self) -> Result<UCred> {
        if let Some(u) = self.ucred {
            return Ok(u);
        }
        let u = self
            .single_fd()
            .ok_or(Errno::EBADF)
            .and_then(getpeercred)
            .inspect_err(|e| {
                log_debug_errno!(e, "{}: Failed to acquire credentials", self.name());
            })?;
        self.ucred = Some(u);
        Ok(u)
    }

    pub fn peer_pidfd(&mut self) -> Result<BorrowedFd<'_>> {
        if self.peer_pidfd.is_none() {
            let fd = self
                .fds
                .single()
                .ok_or(Errno::EBADF)
                .and_then(getpeerpidfd)
                .inspect_err(|e| {
                    log_debug_errno!(e, "{}: Failed to acquire pidfd of peer", self.name());
                })?;
            self.peer_pidfd = Some(fd);
        }
        self.peer_pidfd
            .as_ref()
            .map(AsFd::as_fd)
            .ok_or(Errno::EBADF)
    }

    /// `ENOTSOCK` if this is no socket, `ENOMEDIUM` if it is one of another family.
    fn verify_unix_socket(&self) -> Result<RawFd> {
        let fd = self.fds.single().ok_or(Errno::ENOTSOCK)?;
        if !is_socket(fd)? {
            return Err(Errno::ENOTSOCK);
        }
        if socket_get_family(fd)? != libc::AF_UNIX {
            return Err(Errno::ENOMEDIUM);
        }
        Ok(fd.as_raw_fd())
    }

    pub fn allow_fd_passing_input(&self) -> bool {
        self.allow_fd_passing_input
    }

    pub fn allow_fd_passing_output(&self) -> bool {
        self.allow_fd_passing_output
    }

    pub fn set_allow_fd_passing_input(&mut self, enabled: bool, with_sockopt: bool) -> Result {
        if self.allow_fd_passing_input == enabled {
            return Ok(());
        }
        match self.verify_unix_socket() {
            Ok(fd) => {
                if with_sockopt
                    && let Err(e) = socket_util::set_passrights(fd, enabled)
                    && !errno_is_not_supported(e)
                {
                    log_debug_errno!(
                        e,
                        "{}: Failed to set SO_PASSRIGHTS socket option",
                        self.name()
                    );
                }
            }
            Err(e) if enabled => return Err(e),
            Err(_) => {}
        }
        self.allow_fd_passing_input = enabled;
        Ok(())
    }

    pub fn set_allow_fd_passing_output(&mut self, enabled: bool) -> Result {
        if self.allow_fd_passing_output == enabled {
            return Ok(());
        }
        self.verify_unix_socket()?;
        self.allow_fd_passing_output = enabled;
        Ok(())
    }

    fn log_message(&self, what: &str, m: &Value, sensitive: bool) {
        if !log_enabled(LOG_DEBUG) {
            return;
        }
        let censored: &[&str] = if sensitive { &["/parameters"] } else { &[] };
        if let Ok(text) = json::format_censored(m, FormatFlags::empty(), censored) {
            log_debug!("{}: {what} message: {text}", self.name());
        }
    }

    /// Puts the text of a message into the output buffer.
    fn format_json(&mut self, m: &Value, sensitive: bool) -> Result {
        let mut text = json::format(m, FormatFlags::empty())?.into_bytes();
        text.extend_from_slice(self.delimiter);
        if self.output.size + text.len() > BUFFER_MAX {
            return Err(Errno::ENOBUFS);
        }
        self.log_message("Sending", m, sensitive);

        if self.output.size == 0 {
            // Replaces the old buffer, which erases it if it has to be.
            self.output = Buffer {
                size: text.len(),
                index: 0,
                data: text,
                sensitive,
            };
        } else {
            let size = self.output.size;
            self.output.reallocate(size + text.len());
            self.output.data[size..].copy_from_slice(&text);
            self.output.size += text.len();
            if sensitive {
                erase(&mut text);
                self.output.sensitive = true;
            }
        }
        Ok(())
    }

    /// Moves messages from the queue to the buffer, up to one that has descriptors: those are
    /// sent with the first byte of the buffer, so the message has to start there.
    fn format_queue(&mut self) -> Result {
        while self.output_fds.is_empty() {
            let Some(item) = self.output_queue.front() else {
                break;
            };
            if !item.fds.is_empty() && self.output.size > 0 {
                break;
            }
            let Some(item) = self.output_queue.pop_front() else {
                break;
            };
            self.format_json(&item.data, item.sensitive)?;
            self.output_fds = item.fds;
        }
        Ok(())
    }

    pub fn enqueue(&mut self, m: Value, sensitive: bool, fds: Vec<OwnedFd>) -> Result {
        if fds.is_empty() && self.output_queue.is_empty() {
            return self.format_json(&m, sensitive);
        }
        if self.output_queue.len() >= QUEUE_MAX {
            return Err(Errno::ENOBUFS);
        }
        self.output_queue.push_back(QueueItem {
            data: m,
            sensitive,
            fds,
        });
        Ok(())
    }

    /// Writes what the descriptor takes, and returns whether that was anything.
    pub fn write(&mut self) -> Result<bool> {
        if self.connecting || self.write_disconnected {
            return Ok(false);
        }
        self.format_queue()?;
        if self.output.size == 0 {
            return Ok(false);
        }
        let fd = self.fds.output().ok_or(Errno::EBADF)?;

        let r = if !self.output_fds.is_empty() {
            send_with_fds(fd.as_raw_fd(), self.output.used(), &self.output_fds)
        } else if self.prefer_write {
            nix::unistd::write(fd, self.output.used())
        } else {
            socket_util::send(fd.as_raw_fd(), self.output.used())
        };
        let n = match r {
            Ok(n) => n,
            Err(e) if errno_is_transient(e) => return Ok(false),
            Err(e) if errno_is_disconnect(e) => {
                self.write_disconnected = true;
                return Ok(true);
            }
            Err(e) => return Err(e),
        };

        self.output.consume(n);
        self.output_fds.clear();
        self.mark_activity();
        Ok(true)
    }

    /// How much may be read without going past the end of the next message. Besides what follows
    /// a protocol upgrade, that is about descriptors: read together with a message before it,
    /// a message with descriptors would lose them to that one.
    fn peek_message_boundary(&mut self, fd: RawFd, from: usize) -> Result<usize> {
        let available = self.input.data.len() - from;
        if !self.bounded_reads && !self.allow_fd_passing_input {
            return Ok(available);
        }
        // Packets have their own boundaries, and are truncated if read in parts.
        if self.input_socket_type != libc::SOCK_STREAM && !self.bounded_reads {
            return Ok(available);
        }
        if self.prefer_read {
            return Ok(1);
        }
        match socket_util::recv(fd, &mut self.input.data[from..], libc::MSG_PEEK) {
            // The read that follows sees the same and deals with it.
            Ok(0) => Ok(available),
            Ok(n) => {
                let rescan = self.rescan();
                let new = &self.input.data[from - rescan..from + n];
                Ok(find(new, self.delimiter).map_or(n, |i| i + self.delimiter.len() - rescan))
            }
            Err(e) if errno_is_disconnect(e) => Ok(available),
            Err(e) if errno_is_transient(e) => Ok(1),
            Err(e) => Err(log_debug_errno!(
                e,
                "{}: Failed to peek message boundary",
                self.name()
            )),
        }
    }

    /// How many bytes at the end of the input may be the start of a delimiter that is not complete.
    fn rescan(&self) -> usize {
        self.input.size.min(self.delimiter.len() - 1)
    }

    /// Reads what there is, and returns whether anything happened.
    pub fn read(&mut self) -> Result<bool> {
        if self.connecting || self.input_unscanned > 0 || self.read_disconnected {
            return Ok(false);
        }
        if self.input.size >= BUFFER_MAX {
            return Err(Errno::ENOBUFS);
        }
        let fd = self.input_fd().ok_or(Errno::EBADF)?;

        self.input.sensitive = self.input_sensitive;
        if self.input.data.len() <= self.input.index + self.input.size {
            let size = self.input.size;
            // Growing in proportion to the size keeps the copying for large messages bounded.
            let add = READ_SIZE.max(size).min(BUFFER_MAX - size);
            self.input.reallocate(size + add);
        }
        let from = self.input.index + self.input.size;
        let rs = self.peek_message_boundary(fd, from)?;
        let buf = &mut self.input.data[from..from + rs];

        let mut fds = Vec::new();
        let r = if self.allow_fd_passing_input {
            recv_with_fds(fd, buf).and_then(|received| {
                if received.flags & libc::MSG_TRUNC != 0 {
                    return Err(Errno::EXFULL);
                }
                if received.flags & libc::MSG_CTRUNC == 0 {
                    fds = received.fds;
                } else {
                    // Typically a security module that does not let the descriptors pass. The
                    // method will fail when it looks for them, which tells the peer more than a
                    // closed connection.
                    log_debug!(
                        "{}: SCM_RIGHTS truncated on inbound message, dropping received file descriptors.",
                        self.description.as_deref().unwrap_or("json-stream")
                    );
                }
                Ok(received.n)
            })
        } else if self.prefer_read {
            let fd = self.fds.input().ok_or(Errno::EBADF)?;
            nix::unistd::read(fd, buf)
        } else {
            socket_util::recv(fd, buf, 0)
        };
        let n = match r {
            Ok(n) => n,
            Err(e) if errno_is_transient(e) => return Ok(false),
            Err(e) if errno_is_disconnect(e) => 0,
            Err(e) => return Err(e),
        };
        if n == 0 {
            self.read_disconnected = true;
            return Ok(true);
        }
        if !fds.is_empty() {
            // Descriptors come with the first byte of a message, or not at all.
            if self.input.size != 0 {
                return Err(Errno::EPROTO);
            }
            self.input_fds.extend(fds.into_iter().map(Some));
        }
        let rescan = self.rescan();
        self.input.size += n;
        self.input_unscanned = rescan + n;
        Ok(true)
    }

    /// The next message from the buffer, if there is a whole one.
    pub fn parse(&mut self) -> Result<Option<Value>> {
        if self.input_unscanned == 0 {
            return Ok(None);
        }
        let used = self.input.used();
        let scanned = used.len() - self.input_unscanned;
        let Some(end) = find(&used[scanned..], self.delimiter) else {
            self.input_unscanned = 0;
            return Ok(None);
        };
        let end = scanned + end;

        let r = json::parse(&used[..end], ParseFlags::MUST_BE_OBJECT);
        match r {
            Ok(v) => {
                self.input.consume(end + self.delimiter.len());
                self.input_unscanned = self.input.size;
                self.log_message("Received", &v, self.input_sensitive);
                Ok(Some(v))
            }
            Err(e) => {
                let all = self.input.size;
                self.input.consume(all);
                self.input_unscanned = 0;
                Err(log_debug_errno!(
                    e.errno,
                    "{}: Failed to parse JSON object",
                    self.name()
                ))
            }
        }
    }
}

fn find(data: &[u8], delimiter: &[u8]) -> Option<usize> {
    match delimiter {
        [byte] => data.iter().position(|c| c == byte),
        _ => data.windows(delimiter.len()).position(|w| w == delimiter),
    }
}

fn is_socket(fd: BorrowedFd<'_>) -> Result<bool> {
    let st = nix::sys::stat::fstat(fd)?;
    Ok(st.st_mode & libc::S_IFMT == libc::S_IFSOCK)
}
