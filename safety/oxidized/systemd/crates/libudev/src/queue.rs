use std::ffi::{CStr, c_int, c_ulonglong};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::ptr;

use nix::sys::inotify::{InitFlags, Inotify};
use nix::unistd::{AccessFlags, access};
use sd_basic::inotify_util::inotify_add_watch;
use sd_basic::io_util::flush_fd;
use sd_basic::{Errno, Result};

use crate::list::udev_list_entry;
use crate::{no, udev};

const EINVAL: c_int = -(Errno::EINVAL as c_int);

pub struct udev_queue {
    udev: *mut udev,
    n_ref: u32,
    fd: Option<OwnedFd>,
}

ref_unref!(udev_queue, udev_queue_ref, udev_queue_unref);

#[unsafe(no_mangle)]
pub extern "C" fn udev_queue_new(udev: *mut udev) -> *mut udev_queue {
    Box::into_raw(Box::new(udev_queue {
        udev,
        n_ref: 1,
        fd: None,
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_queue_get_udev(udev_queue: *mut udev_queue) -> *mut udev {
    assert_return_errno!(!udev_queue.is_null(), ptr::null_mut());
    // SAFETY: a queue context.
    unsafe { (*udev_queue).udev }
}

fn exists(path: &CStr) -> Result {
    access(path, AccessFlags::F_OK)
}

fn is_empty() -> c_int {
    (exists(c"/run/udev/queue") == Err(Errno::ENOENT)).into()
}

#[unsafe(no_mangle)]
pub extern "C" fn udev_queue_get_kernel_seqnum(_udev_queue: *mut udev_queue) -> c_ulonglong {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn udev_queue_get_udev_seqnum(_udev_queue: *mut udev_queue) -> c_ulonglong {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn udev_queue_get_udev_is_active(_udev_queue: *mut udev_queue) -> c_int {
    exists(c"/run/udev/control").is_ok().into()
}

#[unsafe(no_mangle)]
pub extern "C" fn udev_queue_get_queue_is_empty(_udev_queue: *mut udev_queue) -> c_int {
    is_empty()
}

#[unsafe(no_mangle)]
pub extern "C" fn udev_queue_get_seqnum_sequence_is_finished(
    _udev_queue: *mut udev_queue,
    _start: c_ulonglong,
    _end: c_ulonglong,
) -> c_int {
    is_empty()
}

#[unsafe(no_mangle)]
pub extern "C" fn udev_queue_get_seqnum_is_finished(
    _udev_queue: *mut udev_queue,
    _seqnum: c_ulonglong,
) -> c_int {
    is_empty()
}

#[unsafe(no_mangle)]
pub extern "C" fn udev_queue_get_queued_list_entry(
    _udev_queue: *mut udev_queue,
) -> *mut udev_list_entry {
    no(Errno::ENODATA)
}

fn watch() -> Result<OwnedFd> {
    let fd: OwnedFd = Inotify::init(InitFlags::IN_CLOEXEC)?.into();
    inotify_add_watch(fd.as_fd(), "/run/udev", libc::IN_DELETE)?;
    Ok(fd)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_queue_get_fd(udev_queue: *mut udev_queue) -> c_int {
    assert_return!(!udev_queue.is_null(), EINVAL);
    // SAFETY: a queue context.
    let fd = unsafe { &mut (*udev_queue).fd };
    if let Some(fd) = fd {
        return fd.as_raw_fd();
    }
    match watch() {
        Ok(new) => fd.insert(new).as_raw_fd(),
        Err(e) => -(e as c_int),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn udev_queue_flush(udev_queue: *mut udev_queue) -> c_int {
    assert_return!(!udev_queue.is_null(), EINVAL);
    // SAFETY: a queue context.
    let Some(fd) = (unsafe { &(*udev_queue).fd }) else {
        return EINVAL;
    };
    flush_fd(fd.as_fd()).map_or_else(|e| -(e as c_int), |_n| 0)
}
