//! Watching files and directories. The kernel has one watch for each inode and inotify descriptor, however many sources want it, and there
//! is one descriptor for each priority.

use std::collections::HashMap;
use std::ffi::{CString, c_int};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::ptr;

use sd_basic::fd_util::borrow_fd;
use sd_basic::inotify_util::inotify_add_watch_fd;
use sd_basic::stat_util::proc_mounted;
use sd_basic::{Errno, Result, log_debug};

use super::source::{epoll_add, epoll_delete, move_above_stdio};
use super::{
    Links, Wakeup, event_origin_changed, list_prepend, list_remove, safe_close, sd_event,
    sd_event_source,
};

/// `INOTIFY_EVENT_MAX`: an event with the longest name that there can be.
const EVENT_MAX: usize = size_of::<libc::inotify_event>() + libc::NAME_MAX as usize + 1;

#[repr(C, align(8))]
pub(super) struct Buffer(pub(super) [u8; EVENT_MAX]);

pub(super) struct InodeData {
    pub(super) dev: libc::dev_t,
    pub(super) ino: libc::ino_t,
    /// Open until the next iteration, since a source can only move to another priority with the inode in hand.
    pub(super) fd: c_int,
    /// Unknown without /proc.
    pub(super) path: Option<CString>,
    pub(super) wd: c_int,
    /// What all sources of this inode want, as the kernel was told.
    combined_mask: u32,
    pub(super) event_sources: *mut sd_event_source,
    pub(super) inotify_data: *mut InotifyData,
    pub(super) to_close: Links<InodeData>,
}

#[repr(C)]
pub(super) struct InotifyData {
    wakeup: Wakeup,
    pub(super) fd: c_int,
    pub(super) priority: i64,
    pub(super) inodes: HashMap<(libc::dev_t, libc::ino_t), *mut InodeData>,
    pub(super) wd: HashMap<c_int, *mut InodeData>,
    /// How many sources wait for being dispatched. As long as there are any, no more events are read.
    pub(super) n_pending: u32,
    /// Not freed as long as this is not zero.
    pub(super) n_busy: u32,
    pub(super) buffered: Links<InotifyData>,
    pub(super) buffer_filled: usize,
    pub(super) buffer: Buffer,
}

unsafe fn event_free_inotify_data(e: *mut sd_event, d: *mut InotifyData) {
    assert!(
        (*d).inodes.is_empty() && (*d).wd.is_empty(),
        "inodes are still watched"
    );
    if (*d).buffer_filled > 0 {
        list_remove!(buffered, &raw mut (*e).buffered_inotify_data_list, d);
    }
    (*e).inotify_data.remove(&(*d).priority);
    if (*d).fd >= 0 {
        if !event_origin_changed(e) {
            epoll_delete((*e).epoll_fd, (*d).fd);
        }
        safe_close((*d).fd);
    }
    drop(Box::from_raw(d));
}

/// The descriptor for a priority, and whether it is new.
unsafe fn event_make_inotify_data(
    e: *mut sd_event,
    priority: i64,
) -> Result<(*mut InotifyData, bool)> {
    if let Some(&d) = (*e).inotify_data.get(&priority) {
        return Ok((d, false));
    }
    let fd = Errno::result(libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC))?;
    let d = Box::into_raw(Box::new(InotifyData {
        wakeup: Wakeup::InotifyData,
        fd: move_above_stdio(fd),
        priority,
        inodes: HashMap::new(),
        wd: HashMap::new(),
        n_pending: 0,
        n_busy: 0,
        buffered: Links::NONE,
        buffer_filled: 0,
        buffer: Buffer([0; EVENT_MAX]),
    }));
    if let Err(error) = epoll_add((*e).epoll_fd, (*d).fd, d as u64) {
        safe_close((*d).fd);
        drop(Box::from_raw(d));
        return Err(error);
    }
    (*e).inotify_data.insert(priority, d);
    Ok((d, true))
}

unsafe fn event_free_inode_data(e: *mut sd_event, d: *mut InodeData) {
    assert!((*d).event_sources.is_null(), "sources still watch this");
    if (*d).fd >= 0 {
        list_remove!(to_close, &raw mut (*e).inode_data_to_close_list, d);
        safe_close((*d).fd);
    }
    let inotify_data = (*d).inotify_data;
    if (*d).wd >= 0 {
        if (*inotify_data).fd >= 0 && !event_origin_changed(e) {
            // EINVAL: the inode is gone and the kernel has removed the watch, which we only learn with the next event.
            let r = Errno::result(libc::inotify_rm_watch((*inotify_data).fd, (*d).wd));
            if let Err(error) = r
                && error != Errno::EINVAL
            {
                log_debug!(
                    "Failed to remove watch descriptor {} from inotify, ignoring: {}",
                    (*d).wd,
                    error.desc()
                );
            }
        }
        (*inotify_data).wd.remove(&(*d).wd);
    }
    (*inotify_data).inodes.remove(&((*d).dev, (*d).ino));
    drop(Box::from_raw(d));
}

pub(super) unsafe fn event_gc_inotify_data(e: *mut sd_event, d: *mut InotifyData) {
    if !d.is_null() && (*d).inodes.is_empty() && (*d).n_busy == 0 {
        event_free_inotify_data(e, d);
    }
}

pub(super) unsafe fn event_gc_inode_data(e: *mut sd_event, d: *mut InodeData) {
    if d.is_null() || !(*d).event_sources.is_null() {
        return;
    }
    let inotify_data = (*d).inotify_data;
    event_free_inode_data(e, d);
    event_gc_inotify_data(e, inotify_data);
}

unsafe fn event_make_inode_data(
    inotify_data: *mut InotifyData,
    dev: libc::dev_t,
    ino: libc::ino_t,
) -> (*mut InodeData, bool) {
    if let Some(&d) = (*inotify_data).inodes.get(&(dev, ino)) {
        return (d, false);
    }
    let d = Box::into_raw(Box::new(InodeData {
        dev,
        ino,
        fd: -libc::EBADF,
        path: None,
        wd: -1,
        combined_mask: 0,
        event_sources: ptr::null_mut(),
        inotify_data,
        to_close: Links::NONE,
    }));
    (*inotify_data).inodes.insert((dev, ino), d);
    (d, true)
}

/// All sources count, also those that are off: later there is no way to change the mask, so what is not wanted is dropped here.
unsafe fn inode_data_determine_mask(d: *const InodeData) -> u32 {
    let mut excl_unlink = libc::IN_EXCL_UNLINK;
    let mut combined = 0;
    let mut s = (*d).event_sources;
    while !s.is_null() {
        let mask = (*s).data.inotify.mask;
        excl_unlink &= mask;
        combined |= mask;
        s = (*s).by_inode_data.next;
    }
    let per_source =
        libc::IN_ONESHOT | libc::IN_DONT_FOLLOW | libc::IN_ONLYDIR | libc::IN_EXCL_UNLINK;
    combined & !per_source | excl_unlink
}

unsafe fn inode_data_realize_watch(d: *mut InodeData) -> Result {
    let combined_mask = inode_data_determine_mask(d);
    if (*d).wd >= 0 && combined_mask == (*d).combined_mask {
        return Ok(());
    }
    let inotify_data = (*d).inotify_data;
    let inotify_fd = (*inotify_data).fd;
    let wd = inotify_add_watch_fd(borrow_fd(inotify_fd), borrow_fd((*d).fd), combined_mask)?;
    if (*d).wd < 0 {
        (*inotify_data).wd.insert(wd, d);
        (*d).wd = wd;
    } else if (*d).wd != wd {
        log_debug!("Weird, the watch descriptor we already knew for this inode changed?");
        libc::inotify_rm_watch(inotify_fd, wd);
        return Err(Errno::EINVAL);
    }
    (*d).combined_mask = combined_mask;
    Ok(())
}

/// `None` without /proc. The path may not be UTF-8.
fn path_of(fd: c_int) -> Result<Option<CString>> {
    match std::fs::read_link(format!("/proc/self/fd/{fd}")) {
        Ok(path) => Ok(CString::new(path.into_os_string().into_vec()).ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if proc_mounted() == Ok(false) {
                Ok(None)
            } else {
                Err(Errno::EBADF)
            }
        }
        Err(e) => Err(Errno::from_raw(e.raw_os_error().unwrap_or(libc::EIO))),
    }
}

/// Gives the inode a descriptor that it keeps until the next iteration.
unsafe fn inode_data_open(e: *mut sd_event, d: *mut InodeData, fd: OwnedFd) -> Result {
    (*d).fd = fd.into_raw_fd();
    list_prepend!(to_close, &raw mut (*e).inode_data_to_close_list, d);
    (*d).path = path_of((*d).fd)?;
    Ok(())
}

unsafe fn duplicate(fd: c_int) -> Result<OwnedFd> {
    let fd = Errno::result(libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3))?;
    Ok(OwnedFd::from_raw_fd(fd))
}

/// Lets `s` watch what `fd` is, which is taken if it was given to us.
pub(super) unsafe fn source_watch(
    s: *mut sd_event_source,
    fd: c_int,
    donated: Option<OwnedFd>,
    st: &libc::stat,
) -> Result {
    let e = (*s).event;
    let (inotify_data, _) = event_make_inotify_data(e, (*s).priority)?;
    let (inode_data, _) = event_make_inode_data(inotify_data, st.st_dev, st.st_ino);
    if (*inode_data).fd < 0 {
        let opened = match donated {
            Some(fd) => Ok(fd),
            None => duplicate(fd),
        }
        .and_then(|fd| inode_data_open(e, inode_data, fd));
        if let Err(error) = opened {
            event_gc_inode_data(e, inode_data);
            return Err(error);
        }
    }
    list_prepend!(by_inode_data, &raw mut (*inode_data).event_sources, s);
    (*s).data.inotify.inode_data = inode_data;
    // If this fails the caller frees the source, and with it whatever only it has needed.
    inode_data_realize_watch(inode_data)
}

/// Moves `s` to the descriptor of another priority. `EOPNOTSUPP` once an iteration has begun after it was added.
pub(super) unsafe fn source_set_inotify_priority(s: *mut sd_event_source, priority: i64) -> Result {
    let e = (*s).event;
    let old = (*s).data.inotify.inode_data;
    if (*old).fd < 0 {
        return Err(Errno::EOPNOTSUPP);
    }
    let (inotify_data, new_inotify_data) = event_make_inotify_data(e, priority)?;
    let (new, new_inode_data) = event_make_inode_data(inotify_data, (*old).dev, (*old).ino);

    let r = (|| {
        if (*new).fd < 0 {
            inode_data_open(e, new, duplicate((*old).fd)?)?;
        }
        list_remove!(by_inode_data, &raw mut (*old).event_sources, s);
        list_prepend!(by_inode_data, &raw mut (*new).event_sources, s);
        (*s).data.inotify.inode_data = new;
        inode_data_realize_watch(new).inspect_err(|_| {
            list_remove!(by_inode_data, &raw mut (*new).event_sources, s);
            list_prepend!(by_inode_data, &raw mut (*old).event_sources, s);
            (*s).data.inotify.inode_data = old;
        })
    })();
    if let Err(error) = r {
        if new_inode_data {
            event_free_inode_data(e, new);
        }
        if new_inotify_data {
            event_free_inotify_data(e, inotify_data);
        }
        return Err(error);
    }
    (*s).priority = priority;
    event_gc_inode_data(e, old);
    Ok(())
}

/// The descriptors would keep file systems busy.
pub(super) unsafe fn event_close_inode_data_fds(e: *mut sd_event) {
    while !(*e).inode_data_to_close_list.is_null() {
        let d = (*e).inode_data_to_close_list;
        (*d).fd = safe_close((*d).fd);
        list_remove!(to_close, &raw mut (*e).inode_data_to_close_list, d);
    }
}

pub(super) fn open_path(path: &std::ffi::CStr, mask: u32) -> Result<OwnedFd> {
    let mut flags = libc::O_PATH | libc::O_CLOEXEC;
    if mask & libc::IN_ONLYDIR != 0 {
        flags |= libc::O_DIRECTORY;
    }
    if mask & libc::IN_DONT_FOLLOW != 0 {
        flags |= libc::O_NOFOLLOW;
    }
    // SAFETY: a C string, and a descriptor that nobody else has.
    unsafe {
        let fd = Errno::result(libc::open(path.as_ptr(), flags))?;
        let fd = OwnedFd::from_raw_fd(fd);
        debug_assert!(fd.as_raw_fd() >= 0, "a negative descriptor");
        Ok(fd)
    }
}
