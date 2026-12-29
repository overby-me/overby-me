//! Sources for resource pressure (PSI), upstream's `sd_event_add_memory_pressure()` and so on.

use std::cell::RefCell;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, SFlag, fstat};
use sd_basic::cgroup_util::cg_pid_get_path;
use sd_basic::common_signal::trim_memory;
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_is_transient;
use sd_basic::fd_util::fd_reopen;
use sd_basic::filesystems::{CGROUP2_SUPER_MAGIC, PROC_SUPER_MAGIC};
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::io_util::flush_fd;
use sd_basic::path_util::{path_equal, path_is_absolute, path_is_normalized, path_join};
use sd_basic::psi_util::is_pressure_supported;
use sd_basic::socket_util::{connect_unix_inode, socket};
use sd_basic::stat_util::fd_is_fs_type;
use sd_basic::time::{USEC_PER_MSEC, USEC_PER_SEC, Usec};
use sd_basic::{Errno, Result, log_debug, log_debug_errno};

use crate::{Enabled, EventLoop, Fired, Handler, HasEventLoop, SourceId};

/// The middle one of the levels that Android and GNOME use, but measured over 2 s: that is what
/// the kernel allows without privileges.
pub const PRESSURE_DEFAULT_THRESHOLD_USEC: Usec = 200 * USEC_PER_MSEC;
pub const PRESSURE_DEFAULT_WINDOW_USEC: Usec = 2 * USEC_PER_SEC;

const EPOLLIN: u32 = libc::EPOLLIN as u32;
const EPOLLOUT: u32 = libc::EPOLLOUT as u32;
const EPOLLPRI: u32 = libc::EPOLLPRI as u32;
const EPOLL_ERRORS: u32 = (libc::EPOLLHUP | libc::EPOLLERR | libc::EPOLLRDHUP) as u32;

/// What will be watched, before it is added to a loop.
pub struct PressureWatch {
    fd: OwnedFd,
    is_memory: bool,
    /// Has to be written before there is any event.
    write_buffer: Vec<u8>,
    events: u32,
    /// The parameters were given to us and are not to be changed.
    locked: bool,
}

/// The path from the environment, with what to write to it.
fn watch_from_environment(resource: &str) -> Result<Option<(String, Vec<u8>)>> {
    let prefix = resource.to_ascii_uppercase();
    let variable = format!("{prefix}_PRESSURE_WATCH");
    let Some(path) = secure_getenv(&variable) else {
        return Ok(None);
    };
    if path.is_empty() || path_equal(&path, "/dev/null") {
        log_debug!("Pressure logic is explicitly disabled via ${variable}.");
        return Err(Errno::EHOSTDOWN);
    }
    if !path_is_absolute(&path) || !path_is_normalized(&path) {
        log_debug!("${variable} set to invalid path: {path}");
        return Err(Errno::EBADMSG);
    }
    let data = secure_getenv(&format!("{prefix}_PRESSURE_WRITE"))
        .map(|e| unbase64mem(&e))
        .transpose()?;
    Ok(Some((path, data.unwrap_or_default())))
}

fn period(threshold: Usec, window: Usec) -> Vec<u8> {
    format!("some {threshold} {window}\0").into_bytes()
}

fn open_path(path: &str) -> Result<OwnedFd> {
    open(path, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty())
}

/// Our own cgroup, or the whole system if there is no such file, e.g. since the controller is not
/// delegated to us.
fn open_local(resource: &str) -> Result<OwnedFd> {
    if !is_pressure_supported()? {
        return Err(Errno::EOPNOTSUPP);
    }
    let path = path_join(&[
        "/sys/fs/cgroup",
        &cg_pid_get_path(0)?,
        &format!("{resource}.pressure"),
    ]);
    match open_path(&path) {
        Err(Errno::ENOENT) => {}
        r => return r,
    }
    match open_path(&format!("/proc/pressure/{resource}")) {
        Err(Errno::ENOENT) => Err(Errno::EOPNOTSUPP),
        r => r,
    }
}

/// Opens what an `O_PATH` descriptor refers to, for writing as well if there is something to write. Returns also what to poll for.
fn open_watch(path_fd: BorrowedFd<'_>, write: bool) -> Result<(OwnedFd, u32)> {
    let kind = SFlag::from_bits_truncate(fstat(path_fd)?.st_mode) & SFlag::S_IFMT;
    match kind {
        SFlag::S_IFSOCK => {
            let fd = socket(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                0,
            )?;
            connect_unix_inode(fd.as_fd(), path_fd)?;
            Ok((fd, EPOLLIN))
        }
        SFlag::S_IFREG | SFlag::S_IFIFO | SFlag::S_IFCHR => {
            let mode = if write {
                OFlag::O_RDWR
            } else {
                OFlag::O_RDONLY
            };
            let flags = mode | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
            let fd = fd_reopen(path_fd, flags)?;
            if kind != SFlag::S_IFREG {
                Ok((fd, EPOLLIN))
            } else if fd_is_fs_type(fd.as_fd(), PROC_SUPER_MAGIC)?
                || fd_is_fs_type(fd.as_fd(), CGROUP2_SUPER_MAGIC)?
            {
                Ok((fd, EPOLLPRI))
            } else {
                Err(Errno::ENOTTY)
            }
        }
        SFlag::S_IFDIR => Err(Errno::EISDIR),
        _ => Err(Errno::EBADF),
    }
}
impl PressureWatch {
    /// `resource` is `memory`, `cpu` or `io`. `EHOSTDOWN` if the environment turns this off, and
    /// `EOPNOTSUPP` if the kernel does not support it.
    pub fn new(resource: &str) -> Result<Self> {
        let (path_fd, write_buffer, locked) = match watch_from_environment(resource)? {
            Some((path, data)) => (open_path(&path)?, data, true),
            None => (
                open_local(resource)?,
                period(
                    PRESSURE_DEFAULT_THRESHOLD_USEC,
                    PRESSURE_DEFAULT_WINDOW_USEC,
                ),
                false,
            ),
        };

        let (fd, events) = open_watch(path_fd.as_fd(), !write_buffer.is_empty())?;
        Ok(Self {
            fd,
            is_memory: resource == "memory",
            write_buffer,
            events,
            locked,
        })
    }

    /// For a loop of another kind: the descriptor, what has to be written to it before it can be polled, the events to poll for, and
    /// whether the parameters may not be changed.
    pub fn into_parts(self) -> (OwnedFd, Vec<u8>, u32, bool) {
        (self.fd, self.write_buffer, self.events, self.locked)
    }

    /// Asks for an event when tasks were stalled for `threshold` within `window`. `EBUSY` if the
    /// environment says how to watch.
    pub fn set_period(&mut self, threshold: Usec, window: Usec) -> Result {
        if threshold == 0 || threshold == Usec::MAX || window == 0 || window == Usec::MAX {
            return Err(Errno::ERANGE);
        }
        if threshold > window {
            return Err(Errno::EINVAL);
        }
        if self.locked {
            return Err(Errno::EBUSY);
        }
        self.write_buffer = period(threshold, window);
        Ok(())
    }
}

/// Writes as much as possible, and removes that from the buffer.
fn write_some(fd: &OwnedFd, buffer: &mut Vec<u8>) -> Result {
    match nix::unistd::write(fd, buffer) {
        Ok(n) => drop(buffer.drain(..n)),
        Err(e) if errno_is_transient(e) => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

impl<M: HasEventLoop + 'static> EventLoop<M> {
    /// Without a handler, memory pressure makes the allocator release memory. For the other kinds
    /// there is no default, but the watch is established.
    pub fn add_pressure(
        &mut self,
        watch: PressureWatch,
        handler: Option<Handler<M>>,
    ) -> Result<SourceId> {
        let PressureWatch {
            fd,
            is_memory,
            mut write_buffer,
            events,
            ..
        } = watch;

        // Kernels with PSI off by default have these files, but only fail here. That is not known
        // to the caller earlier either, so just leave the source off.
        let supported = match write_some(&fd, &mut write_buffer) {
            Ok(()) => true,
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Writing pressure settings to kernel failed, disabling pressure event source"
                );
                false
            }
        };

        let raw = fd.as_raw_fd();
        let initial = if write_buffer.is_empty() {
            events
        } else {
            EPOLLOUT
        };
        let fd = Rc::new(fd);
        let pending = RefCell::new(write_buffer);
        let on_event = Rc::new(move |m: &mut M, source: SourceId, fired: Fired| {
            let Fired::Io { revents, .. } = fired else {
                return Ok(());
            };
            if !pending.borrow().is_empty() {
                write_some(&fd, &mut pending.borrow_mut())?;
                if pending.borrow().is_empty() {
                    m.event_loop().set_io_events(source, events)?;
                }
                return Ok(());
            }
            if revents & (EPOLLIN | EPOLLPRI) == 0 {
                return if revents & EPOLL_ERRORS != 0 {
                    Err(Errno::EIO)
                } else {
                    Ok(())
                };
            }
            if revents & EPOLLIN != 0 {
                flush_fd(fd.as_fd())?;
            }
            match &handler {
                Some(handler) => handler(m, source, fired),
                None if is_memory => {
                    trim_memory();
                    Ok(())
                }
                None => Ok(()),
            }
        });
        let source = self.add_io(raw, initial, on_event)?;
        if !supported {
            self.set_enabled(source, Enabled::Off)?;
        }
        Ok(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The path in the environment may be a socket, which is connected to by its descriptor.
    #[test]
    fn socket_is_connected() {
        let path = std::env::temp_dir().join(format!("test-pressure-{}", std::process::id()));
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let path_fd = open_path(path.to_str().unwrap());
        std::fs::remove_file(&path).unwrap();

        let (fd, events) = open_watch(path_fd.unwrap().as_fd(), false).unwrap();
        assert_eq!(events, EPOLLIN);
        listener.accept().unwrap();
        drop(fd);
    }

    #[test]
    fn period_is_checked() {
        let (fd, _peer) = nix::unistd::pipe().unwrap();
        let mut w = PressureWatch {
            fd,
            is_memory: true,
            write_buffer: Vec::new(),
            events: EPOLLIN,
            locked: false,
        };
        assert_eq!(w.set_period(0, 1), Err(Errno::ERANGE));
        assert_eq!(w.set_period(1, Usec::MAX), Err(Errno::ERANGE));
        assert_eq!(w.set_period(2, 1), Err(Errno::EINVAL));
        assert_eq!(w.set_period(70_000, 1_000_000), Ok(()));
        assert_eq!(w.write_buffer, b"some 70000 1000000\0");
        w.locked = true;
        assert_eq!(w.set_period(1, 2), Err(Errno::EBUSY));
    }
}
