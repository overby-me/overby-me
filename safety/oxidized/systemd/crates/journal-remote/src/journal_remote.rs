//! The server: sources, which can come and go, and the writers they share.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::rc::{Rc, Weak};

use journal_remote::http_server::HttpServer;
use journal_remote::journal_compression_util::CompressionConfigs;
use sd_basic::af_list::af_to_ipv4_ipv6;
use sd_basic::errno::errno_is_accept_again;
use sd_basic::escape::xescape;
use sd_basic::socket_address::{
    Sockaddr, SocketAddress, getpeername, socket_address_print, socknameinfo_pretty,
};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_notice,
    log_warning_errno,
};
use sd_event::{Enabled, EventLoop, HasEventLoop, SourceId};
use sd_journal::journal_file::{JournalFileFlags, JournalMetrics};
use sd_journal::journal_file_util::journal_file_open_reliably;
use sd_journal::journal_importer::ImporterFd;

use crate::journal_remote_parse::RemoteSource;
use crate::journal_remote_write::Writer;

const REMOTE_JOURNAL_PATH: &str = "/var/log/journal/remote";
/// How much of its input a source processes, by lines and fields, before it is the turn of the others.
const STEPS_PER_DISPATCH: u32 = 1024;

sd_basic::string_table! {
    pub enum JournalWriteSplitMode {
        None = "none",
        Host = "host",
    }
}

pub struct RemoteServer {
    pub event: EventLoop<Self>,
    /// SIGINT or SIGTERM have arrived.
    pub exit: bool,
    pub http: HttpServer<Self>,

    /// By descriptor
    pub sources: BTreeMap<RawFd, RemoteSource>,
    /// How many sources and servers there are. When there are none we are done.
    pub active: usize,

    /// By host, if there is a file for each.
    writers: HashMap<String, Weak<RefCell<Writer>>>,
    single_writer: Option<Rc<RefCell<Writer>>>,
    pub event_count: u64,

    /// either the output file or directory
    pub output: String,
    split_mode: JournalWriteSplitMode,
    pub file_flags: JournalFileFlags,
    pub check_trust: bool,
    metrics: JournalMetrics,
    /// What HTTP clients may use.
    pub compression: CompressionConfigs,
}

impl HasEventLoop for RemoteServer {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl RemoteServer {
    /// `journal_remote_server_init()`
    pub fn new(
        output: Option<&str>,
        split_mode: JournalWriteSplitMode,
        file_flags: JournalFileFlags,
        metrics: JournalMetrics,
    ) -> Result<Self> {
        let output = match (output, split_mode) {
            (Some(o), _) => o.to_owned(),
            (None, JournalWriteSplitMode::None) => format!("{REMOTE_JOURNAL_PATH}/remote.journal"),
            (None, JournalWriteSplitMode::Host) => REMOTE_JOURNAL_PATH.to_owned(),
        };
        Ok(Self {
            event: EventLoop::new()
                .map_err(|e| log_error_errno!(e, "Failed to allocate event loop"))?,
            exit: false,
            http: HttpServer::default(),
            sources: BTreeMap::new(),
            active: 0,
            writers: HashMap::new(),
            single_writer: None,
            event_count: 0,
            output,
            split_mode,
            file_flags,
            check_trust: false,
            metrics,
            compression: CompressionConfigs::new(),
        })
    }

    fn open_output(&self, w: &mut Writer, host: &str) -> Result {
        let filename = match self.split_mode {
            JournalWriteSplitMode::None => self.output.clone(),
            JournalWriteSplitMode::Host => {
                format!("{}/remote-{}.journal", self.output, xescape(host, "/ "))
            }
        };
        let f = journal_file_open_reliably(
            &filename,
            libc::O_RDWR | libc::O_CREAT,
            self.file_flags,
            0o640,
            u64::MAX,
            Some(&mut w.metrics),
            &w.mmap,
        )
        .map_err(|e| log_error_errno!(e, "Failed to open output journal {filename}"))?;
        log_debug!("Opened output file {}", f.path);
        w.journal = Some(f);
        Ok(())
    }

    /// `journal_remote_get_writer()`
    pub fn get_writer(&mut self, host: &str) -> Result<Rc<RefCell<Writer>>> {
        let key = match self.split_mode {
            JournalWriteSplitMode::None => "one and only",
            JournalWriteSplitMode::Host => host,
        };
        if let Some(w) = self.writers.get(key).and_then(Weak::upgrade) {
            return Ok(w);
        }
        self.writers.retain(|_, w| w.strong_count() > 0);

        let mut w = Writer::new(&self.output, self.metrics)?;
        self.open_output(&mut w, host)?;
        let w = Rc::new(RefCell::new(w));
        self.writers.insert(key.to_owned(), Rc::downgrade(&w));
        Ok(w)
    }

    /// With one file for everything we know what the writer will be called, so we can create it and verify that
    /// we can create output as expected.
    pub fn open_single_writer(&mut self) -> Result {
        if self.split_mode == JournalWriteSplitMode::None {
            let w = self
                .get_writer("")
                .map_err(|e| log_warning_errno!(e, "Failed to get writer"))?;
            self.single_writer = Some(w);
        }
        Ok(())
    }

    /// Closes everything in upstream's order, in particular the files.
    pub fn destroy(mut self) {
        self.http = HttpServer::default();
        self.sources.clear();
        self.single_writer = None;
    }
}

/// `sd_is_socket()`, of any family and type.
pub fn is_socket(fd: BorrowedFd<'_>, listening: bool) -> Result<bool> {
    let st = nix::sys::stat::fstat(fd)?;
    if st.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return Ok(false);
    }
    let accepting = nix::sys::socket::getsockopt(&fd, nix::sys::socket::sockopt::AcceptConn)?;
    Ok(accepting == listening)
}

fn remove_source(s: &mut RemoteServer, mut source: RemoteSource) {
    s.event.drop_source(&mut source.event);
    s.event.drop_source(&mut source.buffer_event);
    s.active -= 1;
}

pub fn journal_remote_add_source(s: &mut RemoteServer, fd: OwnedFd, name: &str) -> Result {
    let raw = fd.as_raw_fd();
    let writer = s
        .get_writer(name)
        .map_err(|e| log_warning_errno!(e, "Failed to get writer for source {name}"))
        .map_err(|e| log_error_errno!(e, "Failed to create source for fd:{raw}"))?;
    let mut source = RemoteSource::new(ImporterFd::Owned(fd), name.to_owned(), writer);
    s.active += 1;

    let r = register_source(s, &mut source);
    match r {
        Ok(()) => {
            s.sources.insert(raw, source);
            Ok(())
        }
        Err(e) => {
            log_error_errno!(e, "Failed to register event source for fd:{raw}");
            remove_source(s, source);
            Err(e)
        }
    }
}

fn register_source(s: &mut RemoteServer, source: &mut RemoteSource) -> Result {
    let fd = source.fd();
    let handler = Rc::new(move |s: &mut RemoteServer, id, _| {
        let more = handle_raw_source_until_block(s, fd);
        if let Some(source) = s.sources.get(&fd) {
            // We might have more data. We need to rerun the handler until we are sure the buffer is exhausted.
            let buffer_event = source.buffer_event;
            match buffer_event {
                Some(b) => s
                    .event
                    .set_enabled(b, if more { Enabled::On } else { Enabled::Off })?,
                // A regular file, which never blocks.
                None => s.event.set_enabled(id, Enabled::On)?,
            }
        }
        Ok(())
    });

    let events = libc::EPOLLIN | libc::EPOLLRDHUP | libc::EPOLLPRI;
    match s.event.add_io(fd, events as u32, handler.clone()) {
        Ok(id) => {
            source.event = Some(id);
            // Add additional source for buffer processing. It will be enabled later.
            let id = s.event.add_defer(handler)?;
            source.buffer_event = Some(id);
            s.event.set_description(id, "remote-buffer");
            s.event.set_enabled(id, Enabled::Off)?;
        }
        Err(Errno::EPERM) => {
            log_debug!(
                "Falling back to sd_event_add_defer for fd:{fd} ({})",
                source.name()
            );
            let id = s.event.add_defer(handler)?;
            source.event = Some(id);
        }
        Err(e) => return Err(e),
    }
    if let Some(id) = source.event {
        s.event.set_description(id, "remote-source");
    }
    Ok(())
}

/// Returns whether there may be more to read right now.
fn handle_raw_source_until_block(s: &mut RemoteServer, fd: RawFd) -> bool {
    (0..STEPS_PER_DISPATCH).all(|_| journal_remote_handle_raw_source(s, fd))
}

/// Returns true if there might be more data pending, false if data is currently exhausted.
pub fn journal_remote_handle_raw_source(s: &mut RemoteServer, fd: RawFd) -> bool {
    let Some(source) = s.sources.get_mut(&fd) else {
        return false;
    };

    let r = source.process(s.file_flags, &mut s.event_count);
    if source.importer.eof() {
        log_debug!("EOF reached with source {} (fd={fd})", source.name());

        let remaining = source.importer.bytes_remaining();
        if remaining > 0 {
            log_notice!("Premature EOF. {remaining} bytes lost.");
        }
        if let Some(source) = s.sources.remove(&fd) {
            remove_source(s, source);
        }
        log_debug!("{} active sources remaining", s.active);
        return false;
    }
    match r {
        Ok(_) => true,
        Err(Errno::E2BIG) => {
            log_notice!("Entry with too many fields, skipped");
            true
        }
        Err(Errno::EAGAIN) => false,
        Err(e) => {
            // There is no way to skip a line that does not fit into the buffer. Upstream says that it does, and
            // then fills the log with that message for as long as the source exists.
            if e == Errno::ENOBUFS {
                log_notice!("Entry too big, closing {}", source.name());
            }
            log_debug_errno!(e, "Closing connection");
            if let Some(source) = s.sources.remove(&fd) {
                remove_source(s, source);
            }
            false
        }
    }
}

/// Listens for connections, whose data is not in any protocol.
pub fn journal_remote_add_raw_socket(s: &mut RemoteServer, fd: OwnedFd) -> Result {
    let raw = fd.as_raw_fd();
    let handler =
        Rc::new(move |s: &mut RemoteServer, _: SourceId, _| dispatch_raw_connection_event(s, raw));
    let id = s.event.add_io_owned(fd, libc::EPOLLIN as u32, handler)?;
    s.event.set_description(id, "raw-socket");
    s.active += 1;
    Ok(())
}

fn accept_connection(kind: &str, fd: RawFd) -> Result<Option<(OwnedFd, String)>> {
    log_debug!("Accepting new {kind} connection on fd:{fd}");
    let flags = libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    // SAFETY: without room for an address none is stored.
    let fd2 = unsafe { libc::accept4(fd, std::ptr::null_mut(), std::ptr::null_mut(), flags) };
    // SAFETY: the new descriptor is owned by nobody else.
    let fd2 = Errno::result(fd2).map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    let fd2 = match fd2 {
        Ok(fd2) => fd2,
        Err(e) if errno_is_accept_again(e) => return Ok(None),
        Err(e) => return Err(log_error_errno!(e, "accept() on fd:{fd} failed")),
    };

    // Who is gone already has no address anymore.
    let sockaddr = match getpeername(std::os::fd::AsFd::as_fd(&fd2)) {
        Err(Errno::ENOTCONN) => return Ok(None),
        r => {
            r.map_err(|e| log_error_errno!(e, "getpeername() on fd:{} failed", fd2.as_raw_fd()))?
        }
    };
    let family = sockaddr.family();
    if !matches!(
        sockaddr,
        Sockaddr::Inet(_) | Sockaddr::Inet6(_) | Sockaddr::Vsock { .. } | Sockaddr::Unix(_)
    ) {
        log_error!("Rejected {kind} connection with unsupported family {family}");
        return Err(Errno::EINVAL);
    }
    let address = SocketAddress {
        sockaddr,
        socket_type: libc::SOCK_STREAM,
        protocol: 0,
    };
    let a = socket_address_print(&address)
        .map_err(|e| log_error_errno!(e, "socket_address_print()"))?;
    let hostname = socknameinfo_pretty(&address.sockaddr)
        .map_err(|e| log_error_errno!(e, "Resolving hostname failed"))?;

    log_debug!(
        "Accepted {kind} {} connection from {a}",
        af_to_ipv4_ipv6(family).unwrap_or("n/a")
    );
    Ok(Some((fd2, hostname)))
}

fn dispatch_raw_connection_event(s: &mut RemoteServer, fd: RawFd) -> Result {
    match accept_connection("raw", fd)? {
        Some((fd2, hostname)) => journal_remote_add_source(s, fd2, &hostname),
        None => Ok(()),
    }
}

#[cfg(test)]
#[path = "tests/journal_remote.rs"]
mod tests;
