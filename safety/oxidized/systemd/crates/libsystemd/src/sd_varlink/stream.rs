//! `src/libsystemd/sd-json/json-stream.c`: JSON messages with descriptors over a pair of descriptors, each ended by a NUL byte.
//!
//! It works in steps that move as much as C's do, since programs that drive a connection themselves count them.

use std::collections::VecDeque;
use std::ffi::{CString, c_char, c_int, c_void};
use std::mem::zeroed;
use std::ptr;

use sd_basic::Errno;
use sd_basic::errno::{errno_is_disconnect, errno_is_transient};
use sd_basic::fd_util::{borrow_fd, safe_close};
use sd_basic::io_util::ppoll_usec;
use sd_basic::socket_address::{getpeercred, getsockopt_int, setsockopt_int};
use sd_basic::socket_util::{getpeerpidfd, socket_get_family};
use sd_basic::time::{USEC_INFINITY, Usec, now, usec_add, usec_sub_unsigned};
use sd_basic::user_util::uid_is_valid;

use super::{event_result, sd_varlink, sd_varlink_process, varlink_phase};
use crate::ffi::neg;
use crate::sd_event::{
    SD_EVENT_OFF, SD_EVENT_ON, sd_event, sd_event_add_io, sd_event_add_time, sd_event_default,
    sd_event_now, sd_event_ref, sd_event_source, sd_event_source_disable_unref,
    sd_event_source_ref, sd_event_source_set_description, sd_event_source_set_enabled,
    sd_event_source_set_io_events, sd_event_source_set_prepare, sd_event_source_set_priority,
    sd_event_source_set_time, sd_event_unref,
};
use crate::sd_json::{
    CResult, ENOMEM, MUST_BE_OBJECT, Ptr, Variant, format_to_malloc, greedy_realloc,
    is_sensitive_recursive, sd_json_parse,
};

const BUFFER_MAX: usize = 16 * 1024 * 1024;
const READ_SIZE: usize = 64 * 1024;
const QUEUE_MAX: usize = 64 * 1024;
const FDS_MAX: usize = 16 * 1024;

const SO_PASSRIGHTS: c_int = 83;

/// What the state of the connection means for its descriptors.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    /// Waits for a message.
    Reading,
    /// Likewise, but not longer than the timeout.
    AwaitingReply,
    IdleClient,
    PendingOutput,
    Other,
}

impl Phase {
    const fn is_reading(self) -> bool {
        matches!(self, Self::Reading | Self::AwaitingReply)
    }
}

/// Memory of `malloc()`, erased before it is freed if it was sensitive.
struct Buffer {
    p: *mut u8,
    index: usize,
    size: usize,
}

impl Buffer {
    const EMPTY: Self = Self {
        p: ptr::null_mut(),
        index: 0,
        size: 0,
    };

    unsafe fn allocated(&self) -> usize {
        libc::malloc_usable_size(self.p.cast())
    }

    unsafe fn data<'a>(&self) -> &'a [u8] {
        if self.p.is_null() {
            return &[];
        }
        std::slice::from_raw_parts(self.p.add(self.index), self.size)
    }

    unsafe fn free(&mut self, erase: bool) {
        if erase && !self.p.is_null() {
            libc::explicit_bzero(self.p.cast(), self.allocated());
        }
        libc::free(self.p.cast());
        *self = Self::EMPTY;
    }

    unsafe fn consume(&mut self, n: usize) {
        self.size -= n;
        self.index = if self.size == 0 { 0 } else { self.index + n };
    }
}

struct QueueItem {
    data: Variant,
    fds: Vec<c_int>,
}

impl Drop for QueueItem {
    fn drop(&mut self) {
        // SAFETY: they belong to the message.
        unsafe { close_many(&mut self.fds) };
    }
}

/// Those that were given away are negative.
pub(super) unsafe fn close_many(fds: &mut Vec<c_int>) {
    fds.drain(..).for_each(|fd| safe_close(fd));
}

pub(super) struct Stream {
    pub(super) description: Option<CString>,

    pub(super) input_fd: c_int,
    pub(super) output_fd: c_int,
    /// `SO_TYPE`, or 0 if it is no socket.
    input_socket_type: c_int,

    timeout: Usec,
    last_activity: Usec,

    ucred: Option<libc::ucred>,
    peer_pidfd: c_int,
    /// `AF_UNSPEC` if it is no socket.
    family: Option<c_int>,

    event: *mut sd_event,
    input_event_source: *mut sd_event_source,
    output_event_source: *mut sd_event_source,
    time_event_source: *mut sd_event_source,

    input: Buffer,
    /// How many of the last bytes were not searched for the end of a message.
    input_unscanned: usize,
    input_control: Vec<u64>,
    pub(super) input_fds: Vec<c_int>,

    output: Buffer,
    output_fds: Vec<c_int>,
    output_queue: VecDeque<QueueItem>,

    /// Never read beyond the end of a message.
    pub(super) bounded_reads: bool,
    pub(super) input_sensitive: bool,
    pub(super) allow_fd_passing_input: bool,
    pub(super) allow_fd_passing_output: bool,
    /// The first `POLLOUT` says that `connect()` is done. Until then nothing can be sent.
    connecting: bool,
    got_pollhup: bool,
    write_disconnected: bool,
    read_disconnected: bool,
    prefer_read: bool,
    prefer_write: bool,
    output_sensitive: bool,
}

unsafe fn disable_unref(source: *mut *mut sd_event_source) {
    let s = source.replace(ptr::null_mut());
    sd_event_source_disable_unref(s);
}

unsafe extern "C" fn io_callback(
    _source: *mut sd_event_source,
    _fd: c_int,
    revents: u32,
    userdata: *mut c_void,
) -> c_int {
    let v = userdata.cast::<sd_varlink>();
    (*v).stream.handle_revents(revents as c_int);
    sd_varlink_process(v);
    1
}

unsafe extern "C" fn time_callback(
    _source: *mut sd_event_source,
    _usec: u64,
    userdata: *mut c_void,
) -> c_int {
    let v = userdata.cast::<sd_varlink>();
    // Until there is activity again.
    sd_event_source_set_enabled((*v).stream.time_event_source, SD_EVENT_OFF);
    sd_varlink_process(v);
    1
}

unsafe extern "C" fn prepare_callback(
    _source: *mut sd_event_source,
    userdata: *mut c_void,
) -> c_int {
    let v = userdata.cast::<sd_varlink>();
    let phase = varlink_phase(v);
    let s = &raw mut (*v).stream;
    let events = (*s).events(phase);
    let (input, output) = ((*s).input_event_source, (*s).output_event_source);
    let mut r;
    if input == output {
        r = sd_event_source_set_io_events(input, events as u32);
    } else {
        r = sd_event_source_set_io_events(input, (events & libc::POLLIN as c_int) as u32);
        if r >= 0 {
            r = sd_event_source_set_io_events(output, (events & libc::POLLOUT as c_int) as u32);
        }
    }
    if r < 0 {
        return r;
    }
    // The state may have changed since the last iteration.
    (*s).rearm_timer(phase);
    1
}

/// Sends with the descriptors attached, to the first byte.
unsafe fn send_with_fds(fd: c_int, data: &[u8], fds: &[c_int]) -> isize {
    let bytes = size_of_val(fds) as u32;
    let mut control = vec![0u64; (libc::CMSG_SPACE(bytes) as usize).div_ceil(8)];
    let mut iov = libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    };
    let mut mh: libc::msghdr = zeroed();
    mh.msg_iov = &raw mut iov;
    mh.msg_iovlen = 1;
    mh.msg_control = control.as_mut_ptr().cast();
    mh.msg_controllen = libc::CMSG_SPACE(bytes) as _;
    let cmsg = libc::CMSG_FIRSTHDR(&raw const mh);
    (*cmsg).cmsg_len = libc::CMSG_LEN(bytes) as _;
    (*cmsg).cmsg_level = libc::SOL_SOCKET;
    (*cmsg).cmsg_type = libc::SCM_RIGHTS;
    ptr::copy_nonoverlapping(fds.as_ptr().cast(), libc::CMSG_DATA(cmsg), bytes as usize);
    libc::sendmsg(fd, &raw const mh, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)
}

/// The descriptors of a message that was received.
unsafe fn received_fds(mh: &libc::msghdr) -> Vec<c_int> {
    let mut fds = Vec::new();
    let mut cmsg = libc::CMSG_FIRSTHDR(mh);
    while !cmsg.is_null() {
        if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
            let bytes = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
            let mut l = vec![0; bytes / size_of::<c_int>()];
            let data = libc::CMSG_DATA(cmsg);
            ptr::copy_nonoverlapping(data, l.as_mut_ptr().cast(), size_of_val(l.as_slice()));
            fds.append(&mut l);
        }
        cmsg = libc::CMSG_NXTHDR(mh, cmsg);
    }
    fds
}

impl Stream {
    pub(super) const fn new() -> Self {
        Self {
            description: None,
            input_fd: -libc::EBADF,
            output_fd: -libc::EBADF,
            input_socket_type: 0,
            timeout: USEC_INFINITY,
            last_activity: USEC_INFINITY,
            ucred: None,
            peer_pidfd: -libc::EBADF,
            family: None,
            event: ptr::null_mut(),
            input_event_source: ptr::null_mut(),
            output_event_source: ptr::null_mut(),
            time_event_source: ptr::null_mut(),
            input: Buffer::EMPTY,
            input_unscanned: 0,
            input_control: Vec::new(),
            input_fds: Vec::new(),
            output: Buffer::EMPTY,
            output_fds: Vec::new(),
            output_queue: VecDeque::new(),
            bounded_reads: false,
            input_sensitive: false,
            allow_fd_passing_input: false,
            allow_fd_passing_output: false,
            connecting: false,
            got_pollhup: false,
            write_disconnected: false,
            read_disconnected: false,
            prefer_read: false,
            prefer_write: false,
            output_sensitive: false,
        }
    }

    /// Gives everything back. The object itself can still be used.
    pub(super) unsafe fn clear(s: *mut Self) {
        Self::detach_event(s);
        let s = &mut *s;
        s.description = None;
        safe_close(s.input_fd);
        if s.output_fd != s.input_fd {
            safe_close(s.output_fd);
        }
        s.input_fd = -libc::EBADF;
        s.output_fd = -libc::EBADF;
        s.input_socket_type = 0;
        safe_close(s.peer_pidfd);
        s.peer_pidfd = -libc::EBADF;
        s.ucred = None;
        s.family = None;
        close_many(&mut s.input_fds);
        s.input.free(s.input_sensitive);
        s.input_unscanned = 0;
        s.input_control = Vec::new();
        s.output.free(s.output_sensitive);
        s.output_sensitive = false;
        close_many(&mut s.output_fds);
        s.output_queue.clear();
    }

    /// Takes the descriptors, if it does not fail.
    pub(super) unsafe fn attach_fds(&mut self, input_fd: c_int, output_fd: c_int) -> CResult {
        let is_socket = |fd| {
            let mut st: libc::stat = zeroed();
            Errno::result(libc::fstat(fd, &raw mut st))
                .map(|_| st.st_mode & libc::S_IFMT == libc::S_IFSOCK)
                .map_err(neg)
        };
        // Not all that is no socket can be used with recv() and send().
        let prefer_read = !is_socket(input_fd)?;
        let socket_type = if prefer_read {
            0
        } else {
            getsockopt_int(borrow_fd(input_fd), libc::SOL_SOCKET, libc::SO_TYPE).map_err(neg)?
        };
        let prefer_write = if output_fd == input_fd {
            prefer_read
        } else {
            !is_socket(output_fd)?
        };
        self.input_fd = input_fd;
        self.output_fd = output_fd;
        self.input_socket_type = socket_type;
        self.prefer_read = prefer_read;
        self.prefer_write = prefer_write;
        Ok(())
    }

    pub(super) const fn set_connecting(&mut self) {
        self.connecting = true;
    }

    pub(super) const fn has_buffered_input(&self) -> bool {
        self.input.size > 0
    }

    pub(super) fn has_buffered_output(&self) -> CResult<bool> {
        if self.output.size == 0 && self.output_queue.is_empty() {
            return Ok(false);
        }
        if self.write_disconnected {
            return Err(-libc::ECONNRESET);
        }
        Ok(true)
    }

    /// Whether there is nothing left that the connection could be good for.
    pub(super) fn should_disconnect(&self, phase: Phase) -> bool {
        if self.connecting || (self.output.size > 0 && !self.write_disconnected) {
            return false;
        }
        (self.read_disconnected && self.write_disconnected)
            || (phase.is_reading() && self.read_disconnected)
            // Without something to send only POLLHUP tells that the other side is gone.
            || (phase == Phase::IdleClient && (self.write_disconnected || self.got_pollhup))
            || (phase == Phase::PendingOutput
                && (self.write_disconnected || self.output.size == 0)
                && self.got_pollhup)
    }

    pub(super) fn events(&self, phase: Phase) -> c_int {
        if self.connecting {
            return libc::POLLOUT.into();
        }
        let mut events = 0;
        if phase.is_reading() && !self.read_disconnected && self.input_unscanned == 0 {
            events |= libc::POLLIN;
        }
        if !self.write_disconnected && (!self.output_queue.is_empty() || self.output.size > 0) {
            events |= libc::POLLOUT;
        }
        events.into()
    }

    const fn handle_revents(&mut self, revents: c_int) {
        if self.connecting {
            // Whether it worked shows with the first read or write.
            if revents & (libc::POLLOUT | libc::POLLHUP) as c_int != 0 {
                self.connecting = false;
            }
        } else if revents & libc::POLLHUP as c_int != 0 {
            self.got_pollhup = true;
        }
    }

    /// False if nothing happened in that time.
    pub(super) unsafe fn wait(&mut self, phase: Phase, timeout: Usec) -> CResult<bool> {
        let events = self.events(phase) as i16;
        let deadline = self.deadline(phase);
        let timeout = if deadline == USEC_INFINITY {
            timeout
        } else {
            timeout.min(usec_sub_unsigned(deadline, now(libc::CLOCK_MONOTONIC)))
        };
        let poll = |fd, events| libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let mut fds = if self.input_fd == self.output_fd {
            vec![poll(self.input_fd, events)]
        } else {
            vec![
                poll(self.input_fd, events & libc::POLLIN),
                poll(self.output_fd, events & libc::POLLOUT),
            ]
        };
        match ppoll_usec(&mut fds, timeout) {
            // Not a timeout, so the caller shall look at its state again.
            Err(e) if errno_is_transient(e) => return Ok(true),
            Err(e) => return Err(neg(e)),
            Ok(0) => return Ok(false),
            Ok(_) => {}
        }
        self.handle_revents(fds.iter().fold(0, |r, p| r | p.revents).into());
        Ok(true)
    }

    pub(super) fn deadline(&self, phase: Phase) -> Usec {
        if phase == Phase::AwaitingReply {
            usec_add(self.last_activity, self.timeout)
        } else {
            USEC_INFINITY
        }
    }

    unsafe fn rearm_timer(&self, phase: Phase) {
        let source = self.time_event_source;
        if source.is_null() {
            return;
        }
        let deadline = self.deadline(phase);
        if deadline == USEC_INFINITY {
            sd_event_source_set_enabled(source, SD_EVENT_OFF);
        } else if sd_event_source_set_time(source, deadline) >= 0 {
            sd_event_source_set_enabled(source, SD_EVENT_ON);
        }
    }

    pub(super) unsafe fn set_timeout(&mut self, phase: Phase, timeout: Usec) {
        self.timeout = timeout;
        self.rearm_timer(phase);
    }

    pub(super) unsafe fn mark_activity(&mut self, phase: Phase) {
        let mut t = 0;
        let known = !self.event.is_null()
            && sd_event_now(self.event, libc::CLOCK_MONOTONIC, &raw mut t) >= 0;
        self.last_activity = if known { t } else { now(libc::CLOCK_MONOTONIC) };
        self.rearm_timer(phase);
    }

    pub(super) unsafe fn peer_ucred(&mut self) -> CResult<libc::ucred> {
        if let Some(ucred) = self.ucred {
            return Ok(ucred);
        }
        // Whom would it be about, with two of them?
        if self.input_fd != self.output_fd {
            return Err(-libc::EBADF);
        }
        let ucred = getpeercred(borrow_fd(self.input_fd)).map_err(neg)?;
        self.ucred = Some(ucred);
        Ok(ucred)
    }

    pub(super) unsafe fn peer_id(&mut self, id: fn(&libc::ucred) -> u32) -> CResult<u32> {
        let id = id(&self.peer_ucred()?);
        if uid_is_valid(id) {
            Ok(id)
        } else {
            Err(-libc::ENODATA)
        }
    }

    pub(super) const fn known_peer_ucred(&self) -> Option<libc::ucred> {
        self.ucred
    }

    pub(super) const fn set_peer_ucred(&mut self, ucred: libc::ucred) {
        self.ucred = Some(ucred);
    }

    pub(super) unsafe fn peer_pidfd(&mut self) -> CResult<c_int> {
        use std::os::fd::IntoRawFd;
        if self.peer_pidfd < 0 {
            if self.input_fd != self.output_fd {
                return Err(-libc::EBADF);
            }
            self.peer_pidfd = getpeerpidfd(borrow_fd(self.input_fd))
                .map_err(neg)?
                .into_raw_fd();
        }
        Ok(self.peer_pidfd)
    }

    unsafe fn verify_unix_socket(&mut self) -> CResult {
        let family = match self.family {
            Some(family) => family,
            None if self.input_fd < 0 => return Err(-libc::EBADF),
            None if self.input_fd != self.output_fd || self.prefer_read => libc::AF_UNSPEC,
            None => socket_get_family(borrow_fd(self.input_fd)).map_err(neg)?,
        };
        self.family = Some(family);
        match family {
            libc::AF_UNIX => Ok(()),
            libc::AF_UNSPEC => Err(-libc::ENOTSOCK),
            _ => Err(-libc::ENOMEDIUM),
        }
    }

    /// Whether that was a change.
    pub(super) unsafe fn set_allow_fd_passing_input(
        &mut self,
        enabled: bool,
        with_sockopt: bool,
    ) -> CResult<bool> {
        if self.allow_fd_passing_input == enabled {
            return Ok(false);
        }
        if let Err(e) = self.verify_unix_socket() {
            if enabled {
                return Err(e);
            }
            self.allow_fd_passing_input = false;
            return Ok(false);
        }
        if with_sockopt {
            // Since Linux 6.16. Without it descriptors are refused later.
            let _ = setsockopt_int(
                borrow_fd(self.input_fd),
                libc::SOL_SOCKET,
                SO_PASSRIGHTS,
                enabled.into(),
            );
        }
        self.allow_fd_passing_input = enabled;
        Ok(true)
    }

    pub(super) unsafe fn set_allow_fd_passing_output(&mut self, enabled: bool) -> CResult<bool> {
        if self.allow_fd_passing_output == enabled {
            return Ok(false);
        }
        self.verify_unix_socket()?;
        self.allow_fd_passing_output = enabled;
        Ok(true)
    }

    pub(super) const fn event(&self) -> *mut sd_event {
        self.event
    }

    pub(super) unsafe fn detach_event(s: *mut Self) {
        disable_unref(&raw mut (*s).input_event_source);
        disable_unref(&raw mut (*s).output_event_source);
        disable_unref(&raw mut (*s).time_event_source);
        let event = (&raw mut (*s).event).replace(ptr::null_mut());
        sd_event_unref(event);
    }

    /// `v` is the connection that this is a part of.
    pub(super) unsafe fn attach_event(
        s: *mut Self,
        v: *mut sd_varlink,
        event: *mut sd_event,
        priority: i64,
    ) -> CResult {
        if event.is_null() {
            event_result(sd_event_default(&raw mut (*s).event))?;
        } else {
            (*s).event = sd_event_ref(event);
        }
        let r = Self::add_sources(s, v.cast(), priority);
        if r.is_err() {
            Self::detach_event(s);
        }
        r
    }

    unsafe fn add_sources(s: *mut Self, userdata: *mut c_void, priority: i64) -> CResult {
        let event = (*s).event;
        let add_io = |source: *mut *mut sd_event_source, fd| {
            event_result(sd_event_add_io(
                event,
                source,
                fd,
                0,
                Some(io_callback),
                userdata,
            ))
        };
        let input = &raw mut (*s).input_event_source;
        add_io(input, (*s).input_fd)?;
        event_result(sd_event_source_set_prepare(*input, Some(prepare_callback)))?;
        event_result(sd_event_source_set_priority(*input, priority))?;
        sd_event_source_set_description(*input, c"json-stream-input".as_ptr());

        let output = &raw mut (*s).output_event_source;
        if (*s).input_fd == (*s).output_fd {
            output.write(sd_event_source_ref(*input));
        } else {
            add_io(output, (*s).output_fd)?;
            event_result(sd_event_source_set_priority(*output, priority))?;
            sd_event_source_set_description(*output, c"json-stream-output".as_ptr());
        }

        let time = &raw mut (*s).time_event_source;
        event_result(sd_event_add_time(
            event,
            time,
            libc::CLOCK_MONOTONIC,
            0,
            0,
            Some(time_callback),
            userdata,
        ))?;
        event_result(sd_event_source_set_priority(*time, priority))?;
        sd_event_source_set_description(*time, c"json-stream-time".as_ptr());
        sd_event_source_set_enabled(*time, SD_EVENT_OFF);
        (*s).rearm_timer(varlink_phase(userdata.cast()));
        Ok(())
    }

    /// Appends the message to what is to be sent.
    unsafe fn format_json(&mut self, m: Ptr) -> CResult {
        let (text, n) = format_to_malloc(m, 0)?;
        // The NUL byte after the text ends the message.
        let mut text = Buffer {
            p: text.cast(),
            index: 0,
            size: n + 1,
        };
        let output = &mut self.output;
        let size = output.size + text.size;
        let r = if size > BUFFER_MAX {
            Err(-libc::ENOBUFS)
        } else if output.size == 0 {
            output.free(self.output_sensitive);
            self.output_sensitive = false;
            *output = std::mem::replace(&mut text, Buffer::EMPTY);
            Ok(())
        } else if !self.output_sensitive && output.index == 0 {
            greedy_realloc(&raw mut output.p, size).map(|()| {
                ptr::copy_nonoverlapping(text.p, output.p.add(output.size), text.size);
                output.size = size;
            })
        } else {
            let p = libc::malloc(size).cast::<u8>();
            if p.is_null() {
                Err(ENOMEM)
            } else {
                let old = output.data();
                ptr::copy_nonoverlapping(old.as_ptr(), p, old.len());
                ptr::copy_nonoverlapping(text.p, p.add(old.len()), text.size);
                output.free(self.output_sensitive);
                *output = Buffer { p, index: 0, size };
                Ok(())
            }
        };
        let sensitive = is_sensitive_recursive(m);
        text.free(sensitive);
        r?;
        self.output_sensitive |= sensitive;
        Ok(())
    }

    /// Moves messages to the buffer. One with descriptors has to be the only one in it, as they arrive with the first byte.
    unsafe fn format_queue(&mut self) -> CResult {
        while self.output_fds.is_empty()
            && let Some(q) = self.output_queue.front()
        {
            if !q.fds.is_empty() && self.output.size > 0 {
                break;
            }
            let data = q.data.as_ptr();
            self.format_json(data)?;
            if let Some(mut q) = self.output_queue.pop_front() {
                self.output_fds = std::mem::take(&mut q.fds);
            }
        }
        Ok(())
    }

    /// Takes the descriptors, if it does not fail.
    pub(super) unsafe fn enqueue(&mut self, m: Ptr, fds: &mut Vec<c_int>) -> CResult {
        if fds.is_empty() && self.output_queue.is_empty() {
            return self.format_json(m);
        }
        if self.output_queue.len() >= QUEUE_MAX {
            return Err(-libc::ENOBUFS);
        }
        self.output_queue.push_back(QueueItem {
            data: Variant::new_ref(m),
            fds: std::mem::take(fds),
        });
        Ok(())
    }

    /// Like the other steps: true if there was something to do.
    pub(super) unsafe fn write(&mut self, phase: Phase) -> CResult<bool> {
        if self.connecting || self.write_disconnected {
            return Ok(false);
        }
        self.format_queue()?;
        if self.output.size == 0 {
            return Ok(false);
        }
        let data = self.output.data();
        let n = if !self.output_fds.is_empty() {
            send_with_fds(self.output_fd, data, &self.output_fds)
        } else if self.prefer_write {
            libc::write(self.output_fd, data.as_ptr().cast(), data.len())
        } else {
            let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
            libc::send(self.output_fd, data.as_ptr().cast(), data.len(), flags)
        };
        let n = match Errno::result(n) {
            Ok(n) => n as usize,
            Err(e) if errno_is_transient(e) => return Ok(false),
            Err(e) if errno_is_disconnect(e) => {
                self.write_disconnected = true;
                return Ok(true);
            }
            Err(e) => return Err(neg(e)),
        };
        if self.output_sensitive {
            libc::explicit_bzero(self.output.p.add(self.output.index).cast(), n);
        }
        self.output.consume(n);
        if self.output.size == 0 {
            self.output_sensitive = false;
        }
        close_many(&mut self.output_fds);
        self.mark_activity(phase);
        Ok(true)
    }

    /// How much can be read without a part of the next message: that could have descriptors, or be another protocol. Without `MSG_PEEK`
    /// this goes byte by byte.
    unsafe fn message_boundary(&self, p: *mut u8, room: usize) -> CResult<usize> {
        if !self.bounded_reads && !self.allow_fd_passing_input {
            return Ok(room);
        }
        // Other sockets keep messages apart, and lose what is not read.
        if self.input_socket_type != libc::SOCK_STREAM && !self.bounded_reads {
            return Ok(room);
        }
        if self.prefer_read {
            return Ok(1);
        }
        let flags = libc::MSG_PEEK | libc::MSG_DONTWAIT;
        match Errno::result(libc::recv(self.input_fd, p.cast(), room, flags)) {
            // The next call sees the same.
            Err(e) if errno_is_disconnect(e) => Ok(room),
            Ok(0) => Ok(room),
            Err(e) if errno_is_transient(e) => Ok(1),
            Err(e) => Err(neg(e)),
            Ok(peeked) => {
                let peeked = peeked as usize;
                let end = std::slice::from_raw_parts(p, peeked)
                    .iter()
                    .position(|b| *b == 0);
                Ok(end.map_or(peeked, |end| end + 1))
            }
        }
    }

    /// Room after what is there already.
    unsafe fn reserve_input(&mut self) -> CResult {
        let input = &mut self.input;
        if input.allocated() > input.index + input.size {
            return Ok(());
        }
        let size = input.size + READ_SIZE.min(BUFFER_MAX - input.size);
        if input.index == 0 && (!self.input_sensitive || input.size == 0) {
            return greedy_realloc(&raw mut input.p, size);
        }
        let p = libc::malloc(size).cast::<u8>();
        if p.is_null() {
            return Err(ENOMEM);
        }
        let old = input.data();
        ptr::copy_nonoverlapping(old.as_ptr(), p, old.len());
        let size = old.len();
        input.free(self.input_sensitive);
        *input = Buffer { p, index: 0, size };
        Ok(())
    }

    pub(super) unsafe fn read(&mut self) -> CResult<bool> {
        if self.connecting || self.input_unscanned > 0 || self.read_disconnected {
            return Ok(false);
        }
        if self.input.size >= BUFFER_MAX {
            return Err(-libc::ENOBUFS);
        }
        self.reserve_input()?;
        let used = self.input.index + self.input.size;
        let p = self.input.p.add(used);
        let room = self.message_boundary(p, self.input.allocated() - used)?;

        let mut fds = Vec::new();
        let n = if self.allow_fd_passing_input {
            self.receive(p, room, &mut fds)?
        } else if self.prefer_read {
            Errno::result(libc::read(self.input_fd, p.cast(), room))
        } else {
            let flags = libc::MSG_DONTWAIT;
            Errno::result(libc::recv(self.input_fd, p.cast(), room, flags))
        };
        let n = match n {
            Ok(0) => {
                close_many(&mut fds);
                self.read_disconnected = true;
                return Ok(true);
            }
            Ok(n) => n as usize,
            Err(e) if errno_is_transient(e) => return Ok(false),
            Err(e) if errno_is_disconnect(e) => {
                self.read_disconnected = true;
                return Ok(true);
            }
            Err(e) => return Err(neg(e)),
        };
        if !fds.is_empty() && self.input.size != 0 {
            // They have to come with the first byte of a message.
            close_many(&mut fds);
            return Err(-libc::EPROTO);
        }
        self.input_fds.append(&mut fds);
        self.input.size += n;
        self.input_unscanned = n;
        Ok(true)
    }

    unsafe fn receive(
        &mut self,
        p: *mut u8,
        n: usize,
        fds: &mut Vec<c_int>,
    ) -> CResult<Result<isize, Errno>> {
        let control_size = libc::CMSG_SPACE((FDS_MAX * size_of::<c_int>()) as u32) as usize;
        self.input_control.resize(control_size.div_ceil(8), 0);
        let mut iov = libc::iovec {
            iov_base: p.cast(),
            iov_len: n,
        };
        let mut mh: libc::msghdr = zeroed();
        mh.msg_iov = &raw mut iov;
        mh.msg_iovlen = 1;
        mh.msg_control = self.input_control.as_mut_ptr().cast();
        mh.msg_controllen = control_size as _;
        let flags = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
        let n = match Errno::result(libc::recvmsg(self.input_fd, &raw mut mh, flags)) {
            Ok(n) => n,
            Err(e) => return Ok(Err(e)),
        };
        *fds = received_fds(&mh);
        if mh.msg_flags & libc::MSG_TRUNC != 0 {
            close_many(fds);
            return Err(-libc::EXFULL);
        }
        if mh.msg_flags & libc::MSG_CTRUNC != 0 {
            // SELinux did not let all of them through, for example. Whoever wants them tells the peer that they are missing.
            close_many(fds);
        }
        Ok(Ok(n))
    }

    /// The next message, if there is all of it.
    pub(super) unsafe fn parse(&mut self, ret: *mut Ptr) -> CResult<bool> {
        if self.input_unscanned == 0 {
            return Ok(false);
        }
        let data = self.input.data();
        let start = data.len() - self.input_unscanned;
        let Some(end) = data[start..].iter().position(|b| *b == 0) else {
            self.input_unscanned = 0;
            return Ok(false);
        };
        let n = start + end + 1;
        let text = data.as_ptr().cast::<c_char>();
        let r = sd_json_parse(text, MUST_BE_OBJECT, ret, ptr::null_mut(), ptr::null_mut());
        if self.input_sensitive {
            libc::explicit_bzero(text.cast_mut().cast(), n);
        }
        if r < 0 {
            // There is no telling where the next one starts.
            self.input.index = 0;
            self.input.size = 0;
            self.input_unscanned = 0;
            return Err(r);
        }
        self.input.consume(n);
        self.input_unscanned = self.input.size;
        Ok(true)
    }

    pub(super) unsafe fn setsockopt_passrights(fd: c_int, enabled: bool) {
        let fd = borrow_fd(fd);
        let _ = setsockopt_int(fd, libc::SOL_SOCKET, SO_PASSRIGHTS, enabled.into());
    }
}
