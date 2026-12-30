//! `src/shared/dm-util.c`: the device mapper, for what libcryptsetup does not offer.

use std::os::fd::{AsFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat, minor};
use sd_basic::ioctl::{PointerRequest, ioctl_ptr};
use sd_basic::{Errno, Result};

// SAFETY: the structure says how large it is, and ends with what the kernel may write to.
const DM_DEV_STATUS: PointerRequest<Request> = unsafe { PointerRequest::new(0xC138_FD07) };
// SAFETY: as above.
const DM_TARGET_MSG: PointerRequest<Request> = unsafe { PointerRequest::new(0xC138_FD0E) };

const DM_ACTIVE_PRESENT_FLAG: u32 = 1 << 5;

const CANCEL: &[u8; 24] = b"@cancel_deferred_remove\0";

/// `struct dm_ioctl`, with a `struct dm_target_msg` and its text behind it
#[repr(C)]
struct Request {
    version: [u32; 3],
    data_size: u32,
    data_start: u32,
    target_count: u32,
    open_count: i32,
    flags: u32,
    event_nr: u32,
    padding: u32,
    dev: u64,
    name: [u8; 128],
    uuid: [u8; 129],
    data: [u8; 7],
    sector: u64,
    text: [u8; CANCEL.len()],
}

const DATA_START: usize = std::mem::offset_of!(Request, sector);
const _: () = assert!(DATA_START == 312, "the size of struct dm_ioctl");

fn run(request: PointerRequest<Request>, name: &str, text: [u8; CANCEL.len()]) -> Result<Request> {
    let mut rq = Request {
        version: [4, 27, 0],
        data_size: size_of::<Request>() as u32,
        data_start: DATA_START as u32,
        target_count: 0,
        open_count: 0,
        flags: 0,
        event_nr: 0,
        padding: 0,
        dev: 0,
        name: [0; 128],
        uuid: [0; 129],
        data: [0; 7],
        sector: 0,
        text,
    };
    if name.len() >= rq.name.len() {
        return Err(Errno::ENODEV);
    }
    rq.name[..name.len()].copy_from_slice(name.as_bytes());

    let control = open(
        "/dev/mapper/control",
        OFlag::O_RDWR | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    ioctl_ptr(control.as_fd(), request, &mut rq)?;
    Ok(rq)
}

/// Has the device stay after its last user is gone, although it was to be removed then. `ENXIO` if there is no such
/// device, `EBUSY` if it is going away already.
pub fn dm_deferred_remove_cancel(name: &str) -> Result {
    run(DM_TARGET_MSG, name, *CANCEL).map(drop)
}

/// The device that has this name now, which the symlink in /dev may not know yet. `ENXIO` if there is none, or none
/// that is ready for use.
pub(crate) fn dm_active_device(name: &str) -> Result<libc::dev_t> {
    let rq = run(DM_DEV_STATUS, name, [0; CANCEL.len()])?;
    if rq.flags & DM_ACTIVE_PRESENT_FLAG == 0 {
        return Err(Errno::ENXIO);
    }
    Ok(rq.dev)
}

/// Opens the device that has this name now, which cannot go away or be replaced from then on. `ENXIO` if there is none
/// that is ready for use.
pub(crate) fn dm_open(name: &str) -> Result<OwnedFd> {
    let number = dm_active_device(name)?;
    let open = |path: &str| {
        let flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
        open(path, flags, Mode::empty())
    };
    let fd = match open(&format!("/dev/dm-{}", minor(number))) {
        // Without udev and devtmpfs there is only this one.
        Err(Errno::ENOENT) => open(&dm_node(name)),
        r => r,
    }?;
    // The number may have been given to another device before it was opened.
    if fstat(&fd)?.st_rdev != number || dm_active_device(name)? != number {
        return Err(Errno::ENXIO);
    }
    Ok(fd)
}

pub(crate) fn dm_node(name: &str) -> String {
    format!("/dev/mapper/{name}")
}
