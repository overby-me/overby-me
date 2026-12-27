//! The device mapper. Upstream has only `dm_deferred_remove_cancel()` here and leaves the rest to libcryptsetup
//! and libdevmapper; this does the few things that dm-verity takes itself, in the way of those two.

use std::os::fd::{AsFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, SFlag, mknod};
use sd_basic::random_util::random_u64_range;
use sd_basic::time::{USEC_PER_MSEC, USEC_PER_SEC, Usec, now};
use sd_basic::{Errno, Result};

use crate::blkid_util::bytes_at;
use crate::blockdev_util::ioctl_ptr;

const fn dm_request(nr: libc::Ioctl) -> libc::Ioctl {
    0xC138_FD00 | nr
}
const DM_DEV_CREATE: libc::Ioctl = dm_request(3);
const DM_DEV_REMOVE: libc::Ioctl = dm_request(4);
const DM_DEV_SUSPEND: libc::Ioctl = dm_request(6);
const DM_TABLE_LOAD: libc::Ioctl = dm_request(9);
const DM_TABLE_STATUS: libc::Ioctl = dm_request(12);
const DM_TARGET_MSG: libc::Ioctl = dm_request(14);

const DM_READONLY_FLAG: u32 = 1 << 0;
const DM_STATUS_TABLE_FLAG: u32 = 1 << 4;
const DM_BUFFER_FULL_FLAG: u32 = 1 << 8;
const DM_UEVENT_GENERATED_FLAG: u32 = 1 << 13;
const DM_DEFERRED_REMOVE: u32 = 1 << 17;

#[repr(C)]
#[derive(Clone, Copy)]
struct DmIoctl {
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
}

const HEADER: usize = size_of::<DmIoctl>();
const _: () = assert!(HEADER == 312, "the size of struct dm_ioctl");

/// Large enough for a verity table.
const PAYLOAD: usize = 16 * 1024;

#[repr(C, align(8))]
struct DmBuffer {
    header: DmIoctl,
    payload: [u8; PAYLOAD],
}

fn copy_name(field: &mut [u8], s: &str) -> Result {
    if s.len() >= field.len() {
        return Err(Errno::ENODEV);
    }
    field[..s.len()].copy_from_slice(s.as_bytes());
    Ok(())
}

impl DmBuffer {
    fn new(name: &str, flags: u32) -> Result<Box<Self>> {
        // SAFETY: a structure of integers.
        let mut b: Box<Self> = unsafe { Box::new_zeroed().assume_init() };
        b.header.version = [4, 27, 0];
        b.header.data_size = size_of::<Self>() as u32;
        b.header.data_start = HEADER as u32;
        b.header.flags = flags;
        copy_name(&mut b.header.name, name)?;
        Ok(b)
    }

    fn run(&mut self, control: &OwnedFd, request: libc::Ioctl) -> Result {
        ioctl_ptr(control.as_fd(), request, self).map(drop)
    }
}

fn open_control() -> Result<OwnedFd> {
    open(
        "/dev/mapper/control",
        OFlag::O_RDWR | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
}

/// Undoes [`dm_remove_deferred`]. `ENXIO` if there is no such device, `EBUSY` if it is going away already.
pub fn dm_deferred_remove_cancel(name: &str) -> Result {
    let mut b = DmBuffer::new(name, 0)?;
    // A struct dm_target_msg, whose first field is the sector 0.
    let text = b"@cancel_deferred_remove\0";
    b.payload[8..8 + text.len()].copy_from_slice(text);
    b.run(&open_control()?, DM_TARGET_MSG)
}

/// Removes the device, or if it is in use as soon as it is not anymore.
pub(crate) fn dm_remove_deferred(name: &str) -> Result {
    match DmBuffer::new(name, DM_DEFERRED_REMOVE)?.run(&open_control()?, DM_DEV_REMOVE) {
        Err(Errno::ENXIO) => Err(Errno::ENODEV),
        r => r,
    }
}

pub(crate) struct DmTarget {
    pub(crate) kind: String,
    pub(crate) params: String,
}

fn until_nul(b: &[u8]) -> String {
    String::from_utf8_lossy(b.split(|b| *b == 0).next().unwrap_or_default()).into_owned()
}

/// What an active device is made of. `ENODEV` if there is none of that name, or if it is not ready yet.
pub(crate) fn dm_table(name: &str) -> Result<Vec<DmTarget>> {
    let mut b = DmBuffer::new(name, DM_STATUS_TABLE_FLAG)?;
    match b.run(&open_control()?, DM_TABLE_STATUS) {
        Err(Errno::ENXIO) => return Err(Errno::ENODEV),
        r => r?,
    }
    if b.header.flags & DM_BUFFER_FULL_FLAG != 0 {
        return Err(Errno::ENOBUFS);
    }
    let mut targets = Vec::new();
    let mut at = 0;
    // Each is a struct dm_target_spec, with the parameters behind it. The offsets are relative to the first.
    for _ in 0..b.header.target_count {
        let spec = b
            .payload
            .get(at..)
            .filter(|s| s.len() >= 40)
            .ok_or(Errno::EBADMSG)?;
        targets.push(DmTarget {
            kind: until_nul(&spec[24..40]),
            params: until_nul(&spec[40..]),
        });
        at = u32::from_ne_bytes(bytes_at(spec, 20)) as usize;
    }
    if targets.is_empty() {
        Err(Errno::ENODEV)
    } else {
        Ok(targets)
    }
}

/// The semaphore that a udev rule of libdevmapper counts down when it is done with an event. Its number travels
/// along with the event.
struct UdevCookie {
    semid: libc::c_int,
    base: u16,
}

impl UdevCookie {
    const MAGIC: libc::key_t = 0x0D4D << 16;

    fn new() -> Result<Self> {
        for _ in 0..64 {
            // Not 0, which stands for no cookie.
            let base = 1 + random_u64_range(0xffff) as u16;
            let flags = 0o600 | libc::IPC_CREAT | libc::IPC_EXCL;
            // SAFETY: takes no pointers.
            match Errno::result(unsafe {
                libc::semget(Self::MAGIC | libc::key_t::from(base), 1, flags)
            }) {
                Err(Errno::EEXIST) => {}
                Err(e) => return Err(e),
                Ok(semid) => {
                    let cookie = Self { semid, base };
                    // SAFETY: the fourth argument is the value for this command.
                    Errno::result(unsafe {
                        libc::semctl(semid, 0, libc::SETVAL, 1 as libc::c_int)
                    })?;
                    return Ok(cookie);
                }
            }
        }
        Err(Errno::EEXIST)
    }

    /// Whether udev was done within that time.
    fn wait(&self, timeout: Usec) -> Result<bool> {
        let mut op = libc::sembuf {
            sem_num: 0,
            sem_op: 0,
            sem_flg: 0,
        };
        let ts = libc::timespec {
            tv_sec: (timeout / USEC_PER_SEC) as libc::time_t,
            tv_nsec: (timeout % USEC_PER_SEC * 1000) as libc::c_long,
        };
        // SAFETY: both structures outlive the call.
        let r = unsafe { libc::syscall(libc::SYS_semtimedop, self.semid, &mut op, 1usize, &ts) };
        match Errno::result(r) {
            Ok(_) => Ok(true),
            Err(Errno::EAGAIN | Errno::EINTR) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

impl Drop for UdevCookie {
    fn drop(&mut self) {
        // SAFETY: takes no pointers for this command.
        unsafe { libc::semctl(self.semid, 0, libc::IPC_RMID) };
    }
}

pub(crate) fn dm_node(name: &str) -> String {
    format!("/dev/mapper/{name}")
}

/// Creates a read-only device with a single target and waits until its node is there. `EBUSY` if there is a device
/// of that name.
pub(crate) fn dm_create_readonly(
    name: &str,
    uuid: &str,
    sectors: u64,
    target: &DmTarget,
) -> Result {
    const UDEV_TIMEOUT: Usec = 30 * USEC_PER_SEC;

    let control = open_control()?;
    let mut create = DmBuffer::new(name, 0)?;
    let uuid_max = create.header.uuid.len() - 1;
    copy_name(&mut create.header.uuid, &uuid[..uuid.len().min(uuid_max)])?;
    create.run(&control, DM_DEV_CREATE)?;

    let load = || -> Result {
        let mut b = DmBuffer::new(name, DM_READONLY_FLAG)?;
        b.header.target_count = 1;
        let params = target.params.as_bytes();
        if 40 + params.len() >= PAYLOAD {
            return Err(Errno::ENOBUFS);
        }
        b.payload[8..16].copy_from_slice(&sectors.to_ne_bytes());
        b.payload[24..24 + target.kind.len()].copy_from_slice(target.kind.as_bytes());
        b.payload[40..40 + params.len()].copy_from_slice(params);
        b.run(&control, DM_TABLE_LOAD)
    };
    let mut cookie = None;
    let mut resume = || -> Result<u64> {
        // Resuming makes the event that udev acts on. The upper half says that it comes from who knows of the
        // rules, and that nobody makes the nodes if the rules do not.
        const DM_UDEV_DISABLE_LIBRARY_FALLBACK: u32 = 0x20;
        const DM_UDEV_PRIMARY_SOURCE_FLAG: u32 = 0x40;
        let mut b = DmBuffer::new(name, 0)?;
        if std::path::Path::new("/run/udev/control").exists() {
            let c = cookie.insert(UdevCookie::new()?);
            b.header.event_nr = (DM_UDEV_DISABLE_LIBRARY_FALLBACK | DM_UDEV_PRIMARY_SOURCE_FLAG)
                << 16
                | u32::from(c.base);
        }
        b.run(&control, DM_DEV_SUSPEND)?;
        if b.header.flags & DM_UEVENT_GENERATED_FLAG == 0 {
            cookie = None;
        }
        Ok(b.header.dev)
    };
    let dev = match load().and_then(|()| resume()) {
        Ok(dev) => dev,
        Err(e) => {
            if let Err(e) = DmBuffer::new(name, 0).and_then(|mut b| b.run(&control, DM_DEV_REMOVE))
            {
                log_debug_errno!(e, "Failed to remove device '{name}', ignoring");
            }
            return Err(e);
        }
    };

    let node = dm_node(name);
    if let Some(cookie) = cookie {
        // The rule may not be installed, or udev be in another IPC namespace than this process. The symlink is
        // what this is about, so its presence is good enough then.
        let deadline = now(libc::CLOCK_MONOTONIC) + UDEV_TIMEOUT;
        while !cookie.wait(100 * USEC_PER_MSEC)? {
            let there = nix::sys::stat::stat(node.as_str()).is_ok_and(|st| st.st_rdev == dev);
            if there || now(libc::CLOCK_MONOTONIC) >= deadline {
                log_debug!("udev did not report that it is done with device '{name}', continuing.");
                break;
            }
        }
    } else {
        let mode = Mode::S_IRUSR | Mode::S_IWUSR;
        match mknod(node.as_str(), SFlag::S_IFBLK, mode, dev) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(e) => return Err(log_debug_errno!(e, "Failed to create '{node}'")),
        }
    }
    Ok(())
}
