//! `src/shared/loop-util.c`: loopback block devices.

use std::cell::{Cell, RefCell};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use nix::fcntl::{FcntlArg, OFlag, fcntl, open};
use nix::sys::stat::{Mode, fstat, major, minor};
use nix::unistd::fsync;
use sd_basic::data_fd_util::memfd_clone_fd;
use sd_basic::devnum_util::parse_devnum;
use sd_basic::env_util::getenv_bool;
use sd_basic::errno::{
    errno_is_device_absent, errno_is_fs_write_refused, errno_is_ioctl_not_supported,
};
use sd_basic::fd_util::{AT_FDCWD, fd_get_diskseq, fd_get_path, fd_reopen, is_fdcwd};
use sd_basic::fileio::{WriteStringFileFlags, read_one_line_file, write_string_file};
use sd_basic::fs_util::xopenat;
use sd_basic::ioctl::{NumberRequest, PointerRequest, ioctl_arg, ioctl_ptr};
use sd_basic::parse_util::safe_atou64;
use sd_basic::path_util::{path_extract_filename, path_make_absolute_cwd, path_simplify};
use sd_basic::random_util::random_u64_range;
use sd_basic::stat_util::{fd_verify_regular_or_block, stat_verify_block, stat_verify_regular};
use sd_basic::string_util::strna;
use sd_basic::time::{USEC_PER_MSEC, format_timespan, usleep_safe};
use sd_basic::{Errno, Result};
use sd_device::{Device, device_open_from_devnum, log_device_debug, log_device_debug_errno};

use crate::blockdev_util::{
    BlockDeviceLookupFlags, block_device_new_from_fd, block_device_new_from_path,
    block_device_remove_all_partitions, block_device_resize_partition, blockdev_get_device_size,
    blockdev_get_sector_size, blockdev_partscan_enabled_fd,
};
use crate::dissect_image::{probe_partition_table, probe_sector_size};

/// Or'ed into `loop_flags`, next to the `LO_FLAGS_*` of the kernel: insist on a loop device even if
/// the device has no partition table yet, because the caller is going to write one and relies on
/// partition scanning. Otherwise a block device without one is used directly if it cannot scan.
pub const LOOP_DEVICE_MAY_POPULATE_PARTITION_TABLE: u32 = 1 << 16;

pub const LO_FLAGS_READ_ONLY: u32 = 1;
pub const LO_FLAGS_AUTOCLEAR: u32 = 4;
pub const LO_FLAGS_PARTSCAN: u32 = 8;
pub const LO_FLAGS_DIRECT_IO: u32 = 16;
const LOOP_SET_STATUS_SETTABLE_FLAGS: u32 = LO_FLAGS_AUTOCLEAR | LO_FLAGS_PARTSCAN;

// SAFETY: it takes the number of a descriptor.
const LOOP_SET_FD: NumberRequest = unsafe { NumberRequest::new(0x4C00) };
// SAFETY: it takes nothing.
const LOOP_CLR_FD: NumberRequest = unsafe { NumberRequest::new(0x4C01) };
// SAFETY: the structure of the kernel.
const LOOP_SET_STATUS64: PointerRequest<LoopInfo64> = unsafe { PointerRequest::new(0x4C04) };
// SAFETY: as above.
const LOOP_GET_STATUS64: PointerRequest<LoopInfo64> = unsafe { PointerRequest::new(0x4C05) };
// SAFETY: it takes a number.
const LOOP_SET_DIRECT_IO: NumberRequest = unsafe { NumberRequest::new(0x4C08) };
// SAFETY: as above.
const LOOP_SET_BLOCK_SIZE: NumberRequest = unsafe { NumberRequest::new(0x4C09) };
// SAFETY: the structure of the kernel.
const LOOP_CONFIGURE: PointerRequest<LoopConfig> = unsafe { PointerRequest::new(0x4C0A) };
// SAFETY: it takes a number.
const LOOP_CTL_REMOVE: NumberRequest = unsafe { NumberRequest::new(0x4C81) };
// SAFETY: it takes nothing.
const LOOP_CTL_GET_FREE: NumberRequest = unsafe { NumberRequest::new(0x4C82) };

#[repr(C)]
#[derive(Clone, Copy)]
struct LoopInfo64 {
    lo_device: u64,
    lo_inode: u64,
    lo_rdevice: u64,
    lo_offset: u64,
    lo_sizelimit: u64,
    lo_number: u32,
    lo_encrypt_type: u32,
    lo_encrypt_key_size: u32,
    lo_flags: u32,
    lo_file_name: [u8; 64],
    lo_crypt_name: [u8; 64],
    lo_encrypt_key: [u8; 32],
    lo_init: [u64; 2],
}

impl LoopInfo64 {
    fn new() -> Self {
        // SAFETY: a structure of integers.
        unsafe { std::mem::zeroed() }
    }

    fn get(fd: BorrowedFd) -> Result<Self> {
        let mut info = Self::new();
        ioctl_ptr(fd, LOOP_GET_STATUS64, &mut info)?;
        Ok(info)
    }

    fn set(&mut self, fd: BorrowedFd) -> Result {
        ioctl_ptr(fd, LOOP_SET_STATUS64, self).map(drop)
    }
}

#[repr(C)]
struct LoopConfig {
    fd: u32,
    block_size: u32,
    info: LoopInfo64,
    reserved: [u64; 8],
}

/// A loop device, or another block device that is used as if it was one. It is detached when the
/// last reference is dropped, unless it was relinquished.
pub struct LoopDevice {
    /// `None` only while it is dropped.
    fd: Option<OwnedFd>,
    lock_fd: RefCell<Option<OwnedFd>>,
    /// Of `/dev/loop4` it is 4, and `None` if this is another kind of block device.
    pub nr: Option<u32>,
    pub devno: libc::dev_t,
    pub node: String,
    pub dev: Device,
    pub backing_file: Option<String>,
    relinquished: Cell<bool>,
    pub created: bool,
    pub backing_devno: libc::dev_t,
    pub backing_inode: libc::ino_t,
    /// 0 if not known.
    pub diskseq: u64,
    pub sector_size: u32,
    pub device_size: u64,
}

impl LoopDevice {
    /// # Panics
    /// Never: only `drop()` takes the descriptor, to close it before the device is removed.
    #[expect(clippy::expect_used, reason = "nobody can call this after drop()")]
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_ref().expect("the device is open").as_fd()
    }

    /// `LOOP_DEVICE_IS_FOREIGN()`
    pub fn is_foreign(&self) -> bool {
        self.nr.is_none()
    }
}

/// `RET_NERRNO(flock())`
fn flock(fd: BorrowedFd, operation: i32) -> Result {
    // SAFETY: takes no pointers.
    Errno::result(unsafe { libc::flock(fd.as_raw_fd(), operation) }).map(drop)
}

fn open_loop_control() -> Result<OwnedFd> {
    let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NONBLOCK;
    open("/dev/loop-control", flags, Mode::empty())
}

/// Detaches the backing file if it is dropped before the setup is complete. There is none at first.
struct ClearLoopOnDrop<'a>(Option<BorrowedFd<'a>>);

impl Drop for ClearLoopOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(fd) = self.0 {
            let _ = ioctl_arg(fd, LOOP_CLR_FD, 0);
        }
    }
}

fn loop_is_bound(fd: BorrowedFd) -> Result<bool> {
    match LoopInfo64::get(fd) {
        Ok(_) => Ok(true),
        Err(Errno::ENXIO) => Ok(false),
        Err(e) => Err(e),
    }
}

fn open_lock_fd(primary_fd: BorrowedFd, operation: i32) -> Result<OwnedFd> {
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    let lock_fd = fd_reopen(primary_fd, flags)?;
    flock(lock_fd.as_fd(), operation)?;
    Ok(lock_fd)
}

/// `ENOANO` if direct I/O was asked for and is not in effect. Some old kernels then return I/O errors, so
/// that the caller has to start over without it.
fn loop_configure_verify_direct_io(fd: BorrowedFd, c: &LoopConfig) -> Result {
    if c.info.lo_flags & LO_FLAGS_DIRECT_IO != 0 {
        let info = LoopInfo64::get(fd)
            .map_err(|e| log_debug_errno!(e, "Failed to issue LOOP_GET_STATUS64"))?;
        if info.lo_flags & LO_FLAGS_DIRECT_IO == 0 {
            log_debug!("Could not enable direct IO mode, retrying in buffered IO mode.");
            return Err(Errno::ENOANO);
        }
    }
    Ok(())
}

/// Whether the kernel did all that it was asked to, which 5.8 does not.
fn loop_configure_verify(fd: BorrowedFd, c: &LoopConfig) -> Result<bool> {
    let mut broken = false;
    if c.block_size != 0 {
        let ssz = blockdev_get_sector_size(fd)?;
        if ssz != c.block_size {
            log_debug!(
                "LOOP_CONFIGURE didn't honour requested block size {}, got {ssz} instead. Ignoring.",
                c.block_size
            );
            broken = true;
        }
    }
    if c.info.lo_sizelimit != 0 && blockdev_get_device_size(fd)? != c.info.lo_sizelimit {
        log_debug!(
            "LOOP_CONFIGURE is broken, doesn't honour .info.lo_sizelimit. Falling back to LOOP_SET_STATUS64."
        );
        broken = true;
    }
    if c.info.lo_flags & LO_FLAGS_PARTSCAN != 0 && !blockdev_partscan_enabled_fd(fd)? {
        log_debug!(
            "LOOP_CONFIGURE is broken, doesn't honour LO_FLAGS_PARTSCAN. Falling back to LOOP_SET_STATUS64."
        );
        broken = true;
    }
    loop_configure_verify_direct_io(fd, c)?;
    Ok(!broken)
}

fn loop_configure_fallback(fd: BorrowedFd, c: &LoopConfig) -> Result {
    let mut info = c.info;
    info.lo_flags &= LOOP_SET_STATUS_SETTABLE_FLAGS;

    // EAGAIN means that somebody else accesses the device while the offset is changed, in all likelihood
    // udev, which probes a device as soon as something is attached to it.
    let mut n_attempts = 0;
    while let Err(e) = info.set(fd) {
        n_attempts += 1;
        if e != Errno::EAGAIN || n_attempts >= 64 {
            return Err(log_debug_errno!(
                e,
                "Failed to configure loopback block device"
            ));
        }
        let _ = usleep_safe(
            10 * USEC_PER_MSEC + random_u64_range(240 * USEC_PER_MSEC * n_attempts / 64),
        );
    }

    if c.block_size != 0 {
        if let Err(e) = ioctl_arg(fd, LOOP_SET_BLOCK_SIZE, c.block_size.into()) {
            log_debug_errno!(e, "Failed to set sector size, ignoring");
        }
        let ssz = blockdev_get_sector_size(fd)
            .map_err(|e| log_debug_errno!(e, "Failed to read sector size"))?;
        if ssz != c.block_size {
            log_debug!("Sector size of loopback device doesn't match what we requested, refusing.");
            return Err(Errno::EIO);
        }
    }

    if c.info.lo_flags & LO_FLAGS_DIRECT_IO != 0
        && let Err(e) = ioctl_arg(fd, LOOP_SET_DIRECT_IO, 1)
    {
        log_debug_errno!(e, "Failed to enable direct IO mode, ignoring");
    }
    loop_configure_verify_direct_io(fd, c)
}

fn loop_configure(
    nr: u32,
    open_flags: OFlag,
    lock_op: i32,
    c: &mut LoopConfig,
) -> Result<LoopDevice> {
    static LOOP_CONFIGURE_BROKEN: AtomicBool = AtomicBool::new(false);

    let node = format!("/dev/loop{nr}");
    let dev = Device::new_from_devname(&node)
        .map_err(|e| log_debug_errno!(e, "Failed to create sd_device object for \"{node}\""))?;
    let devno = dev
        .devnum()
        .map_err(|e| log_device_debug_errno!(&dev, e, "Failed to get devnum"))?;
    let flags = OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY | open_flags;
    let fd = dev
        .open(flags)
        .map_err(|e| log_device_debug_errno!(&dev, e, "Failed to open device"))?;

    // The lock is on a descriptor of its own, since udev probes a device again when a writable one is closed.
    // It has to go before the device is cleared, which is what the order of the variables does.
    let mut clear = ClearLoopOnDrop(None);
    let lock_fd = open_lock_fd(fd.as_fd(), libc::LOCK_EX)
        .map_err(|e| log_device_debug_errno!(&dev, e, "Failed to acquire lock"))?;
    log_device_debug!(&dev, "Acquired exclusive lock.");

    // Somebody may have attached a file without taking the lock.
    if loop_is_bound(fd.as_fd()).map_err(|e| {
        log_device_debug_errno!(
            &dev,
            e,
            "Failed to check if the loopback block device is bound"
        )
    })? {
        log_device_debug!(
            &dev,
            "The loopback block device is already bound, ignoring."
        );
        return Err(Errno::EBUSY);
    }

    // Some kernels leave partitions behind on a device that is detached.
    if block_device_remove_all_partitions(Some(&dev), Some(fd.as_fd())).map_err(|e| {
        log_device_debug_errno!(
            &dev,
            e,
            "Failed to remove partitions on the loopback block device"
        )
    })? {
        log_device_debug!(&dev, "Removed partitions on the loopback block device.");
        return Err(Errno::EUCLEAN);
    }

    let mut configured = false;
    if !LOOP_CONFIGURE_BROKEN.load(Ordering::Relaxed) {
        match ioctl_ptr(fd.as_fd(), LOOP_CONFIGURE, c) {
            Err(e) if errno_is_ioctl_not_supported(e) => {
                LOOP_CONFIGURE_BROKEN.store(true, Ordering::Relaxed)
            }
            Err(e) => {
                return Err(log_device_debug_errno!(
                    &dev,
                    e,
                    "ioctl(LOOP_CONFIGURE) failed"
                ));
            }
            Ok(_) => {
                clear.0 = Some(fd.as_fd());
                configured = true;
                let ok = loop_configure_verify(fd.as_fd(), c).map_err(|e| {
                    log_device_debug_errno!(
                        &dev,
                        e,
                        "Failed to verify if loopback block device is correctly configured"
                    )
                })?;
                if !ok {
                    // Detaching is asynchronous, so the device cannot be used right away.
                    LOOP_CONFIGURE_BROKEN.store(true, Ordering::Relaxed);
                    return Err(Errno::EBUSY);
                }
            }
        }
    }
    if !configured {
        ioctl_arg(fd.as_fd(), LOOP_SET_FD, c.fd.into())
            .map_err(|e| log_device_debug_errno!(&dev, e, "ioctl(LOOP_SET_FD) failed"))?;
        clear.0 = Some(fd.as_fd());
        loop_configure_fallback(fd.as_fd(), c)?;
    }

    let diskseq = match fd_get_diskseq(fd.as_fd()) {
        Err(Errno::EOPNOTSUPP) => 0,
        r => r.map_err(|e| log_device_debug_errno!(&dev, e, "Failed to get diskseq"))?,
    };

    let lock_fd = match lock_op & !libc::LOCK_NB {
        libc::LOCK_EX => Some(lock_fd),
        libc::LOCK_SH => {
            flock(lock_fd.as_fd(), lock_op)
                .map_err(|e| log_device_debug_errno!(&dev, e, "Failed to downgrade lock level"))?;
            Some(lock_fd)
        }
        _ => None,
    };

    let device_size = blockdev_get_device_size(fd.as_fd())
        .map_err(|e| log_device_debug_errno!(&dev, e, "Failed to get loopback device size"))?;

    // From here on the LoopDevice does it.
    clear.0 = None;
    drop(clear);
    Ok(LoopDevice {
        fd: Some(fd),
        lock_fd: RefCell::new(lock_fd),
        nr: Some(nr),
        devno,
        node,
        dev,
        backing_file: None,
        relinquished: Cell::new(false),
        created: true,
        backing_devno: 0,
        backing_inode: 0,
        diskseq,
        sector_size: c.block_size,
        device_size,
    })
}

fn max_discard_path(fd: BorrowedFd) -> Result<String> {
    let st = fstat(fd)?;
    stat_verify_block(&st)?;
    Ok(format!(
        "/sys/dev/block/{}:{}/queue/discard_max_bytes",
        major(st.st_rdev),
        minor(st.st_rdev)
    ))
}

fn fd_get_max_discard(fd: BorrowedFd) -> Result<u64> {
    safe_atou64(&read_one_line_file(&max_discard_path(fd)?)?)
}

fn fd_set_max_discard(fd: BorrowedFd, max_discard: u64) -> Result {
    write_string_file(
        &max_discard_path(fd)?,
        &max_discard.to_string(),
        WriteStringFileFlags::DISABLE_BUFFER,
    )
}

/// Probing does not read in the units that `O_DIRECT` requires, hence another descriptor if that is set.
fn probe_fd_open(fd: BorrowedFd, f_flags: OFlag) -> Result<Option<OwnedFd>> {
    if !f_flags.contains(OFlag::O_DIRECT) {
        return Ok(None);
    }
    fd_reopen(fd, OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK).map(Some)
}

/// Whether there is a partition table of a kind that dissection looks into.
fn fd_has_partition_table(fd: BorrowedFd) -> Result<bool> {
    Ok(matches!(
        probe_partition_table(fd)?.as_deref(),
        Some("gpt" | "dos")
    ))
}

/// Whether the block device can be used as it is, without a loop device on top.
fn loop_device_can_shortcut(
    fd: BorrowedFd,
    offset: u64,
    size: u64,
    sector_size: u32,
    device_ssz: u32,
    loop_flags: u32,
) -> Result<bool> {
    if offset != 0 || !matches!(size, 0 | u64::MAX) || sector_size != device_ssz {
        return Ok(false);
    }
    if loop_flags & LO_FLAGS_PARTSCAN != 0 && !blockdev_partscan_enabled_fd(fd)? {
        if loop_flags & LOOP_DEVICE_MAY_POPULATE_PARTITION_TABLE != 0 {
            return Ok(false);
        }
        // Without partitions there is nothing to scan, and a loop device on top of e.g. a member of a btrfs
        // with several devices breaks it. An image that cannot be probed must not make this fail.
        return Ok(fd_has_partition_table(fd) == Ok(false));
    }
    Ok(true)
}

fn access_mode(flags: OFlag) -> OFlag {
    flags & OFlag::O_ACCMODE
}

#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::too_many_lines,
    reason = "mirrors loop_device_make_internal(), which is longer"
)]
fn loop_device_make_internal(
    path: Option<&str>,
    fd: BorrowedFd,
    open_flags: Option<OFlag>,
    offset: u64,
    size: u64,
    mut sector_size: u32,
    mut loop_flags: u32,
    lock_op: i32,
) -> Result<Rc<LoopDevice>> {
    let f_flags = OFlag::from_bits_retain(fcntl(fd, FcntlArg::F_GETFL)?);
    let mut open_flags = match open_flags {
        Some(f) => f,
        None => {
            if f_flags.contains(OFlag::O_PATH) {
                log_debug!(
                    "Access mode of image file indicates O_PATH, cannot determine read/write flags."
                );
                return Err(Errno::EBADFD);
            }
            let mode = access_mode(f_flags);
            if !matches!(mode, OFlag::O_RDWR | OFlag::O_RDONLY) {
                log_debug!("Access mode of image file is write only (?)");
                return Err(Errno::EBADFD);
            }
            mode
        }
    };

    let mut own_probe_fd = None;
    if sector_size == u32::MAX {
        own_probe_fd = probe_fd_open(fd, f_flags)?;
        let probe_fd = own_probe_fd.as_ref().map_or(fd, |p| p.as_fd());
        sector_size = match probe_sector_size(probe_fd)? {
            (s, true) => s,
            (_, false) => 0,
        };
    }

    let st = fstat(fd)?;
    let is_block = stat_verify_block(&st).is_ok();
    if is_block {
        let device_ssz = blockdev_get_sector_size(fd)?;
        if sector_size == 0 {
            sector_size = device_ssz;
        }
        if own_probe_fd.is_none() {
            own_probe_fd = probe_fd_open(fd, f_flags)?;
        }
        let probe_fd = own_probe_fd.as_ref().map_or(fd, |p| p.as_fd());
        if loop_device_can_shortcut(probe_fd, offset, size, sector_size, device_ssz, loop_flags)? {
            return loop_device_open_from_fd(fd, open_flags, lock_op);
        }
    } else {
        stat_verify_regular(&st)?;
        if sector_size == 0 {
            sector_size = 512;
        }
    }

    let backing_file = match path {
        Some(p) => path_simplify(&path_make_absolute_cwd(p)?),
        None => fd_get_path(fd)?,
    };

    // The flag for the loop device decides, and O_DIRECT follows: new kernels turn direct I/O on if the
    // descriptor has O_DIRECT.
    let mut reopened_fd = None;
    let direct = loop_flags & LO_FLAGS_DIRECT_IO != 0;
    if direct != f_flags.contains(OFlag::O_DIRECT) {
        let o_direct = if direct {
            OFlag::O_DIRECT
        } else {
            OFlag::empty()
        };
        match fd_reopen(
            fd,
            o_direct | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | open_flags,
        ) {
            Ok(f) => reopened_fd = Some(f),
            Err(e) if !direct => {
                return Err(log_debug_errno!(
                    e,
                    "Failed to reopen file descriptor without O_DIRECT"
                ));
            }
            Err(e) => {
                log_debug_errno_field!(
                    e,
                    "Failed to enable O_DIRECT for backing file descriptor for loopback device. Continuing without."
                );
                loop_flags &= !LO_FLAGS_DIRECT_IO;
            }
        }
    }

    let control = open_loop_control()?;

    // Partition scanning is turned on afterwards: LOOP_CONFIGURE makes the kernel scan twice if udev opens the
    // device in between, and all partitions disappear for a moment then.
    // https://lore.kernel.org/linux-block/20260330081819.652890-1-daan@amutable.com/
    let deferred_partscan = loop_flags & LO_FLAGS_PARTSCAN != 0;
    let mut info = LoopInfo64::new();
    info.lo_flags = loop_flags
        & !(LOOP_DEVICE_MAY_POPULATE_PARTITION_TABLE | LO_FLAGS_READ_ONLY | LO_FLAGS_PARTSCAN)
        | if access_mode(open_flags) == OFlag::O_RDONLY {
            LO_FLAGS_READ_ONLY
        } else {
            0
        }
        | LO_FLAGS_AUTOCLEAR;
    info.lo_offset = offset;
    info.lo_sizelimit = if size == u64::MAX { 0 } else { size };
    let raw = |own: &Option<OwnedFd>| own.as_ref().map_or(fd, |f| f.as_fd()).as_raw_fd() as u32;
    let mut config = LoopConfig {
        fd: raw(&reopened_fd),
        block_size: sector_size,
        info,
        reserved: [0; 8],
    };

    let mut n_attempts = 0;
    let mut d = loop {
        // Locked, so that several of us do not all try the same free device. The order is always this one first
        // and the lock on the loop device second.
        flock(control.as_fd(), libc::LOCK_EX)?;
        let nr = ioctl_arg(control.as_fd(), LOOP_CTL_GET_FREE, 0)?;
        let e = match loop_configure(nr as u32, open_flags, lock_op, &mut config) {
            Ok(d) => break d,
            Err(e) => e,
        };
        // Taken or removed by somebody else, or not usable for a reason that went away.
        if !errno_is_device_absent(e) && !matches!(e, Errno::EBUSY | Errno::EUCLEAN | Errno::ENOANO)
        {
            return Err(e);
        }
        flock(control.as_fd(), libc::LOCK_UN)?;
        n_attempts += 1;
        if n_attempts >= 64 {
            return Err(Errno::EBUSY);
        }

        if e == Errno::ENOANO && config.info.lo_flags & LO_FLAGS_DIRECT_IO != 0 {
            config.info.lo_flags &= !LO_FLAGS_DIRECT_IO;
            open_flags -= OFlag::O_DIRECT;
            let source = reopened_fd.as_ref().map_or(fd, |f| f.as_fd());
            let buffered = fd_reopen(source, OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | open_flags)
                .map_err(|e| {
                    log_debug_errno!(e, "Failed to reopen file descriptor without O_DIRECT")
                })?;
            reopened_fd = Some(buffered);
            config.fd = raw(&reopened_fd);
        }

        let usec = random_u64_range(10 * USEC_PER_MSEC + 240 * USEC_PER_MSEC * n_attempts / 64);
        log_debug!(
            "Trying again after {}.",
            format_timespan(usec, USEC_PER_MSEC)
        );
        let _ = usleep_safe(usec);
    };
    let fd = reopened_fd.as_ref().map_or(fd, |f| f.as_fd());

    if is_block {
        // Otherwise discarding turns into writing zeroes, which is slow, if the device below only does that.
        match fd_get_max_discard(fd) {
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to read 'discard_max_bytes' of backing device, ignoring"
                );
            }
            Ok(n) => {
                if let Err(e) = fd_set_max_discard(d.fd(), n) {
                    log_debug_errno!(
                        e,
                        "Failed to write 'discard_max_bytes' of loop device, ignoring"
                    );
                }
            }
        }
    }

    if deferred_partscan {
        // Opening it once uses up the scan that is pending, while no partitions can appear yet.
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
        drop(fd_reopen(d.fd(), flags).map_err(|e| {
            log_debug_errno!(e, "Failed to reopen loop device to drain partscan flag")
        })?);
        let mut info = LoopInfo64::get(d.fd())
            .map_err(|e| log_debug_errno!(e, "Failed to get loop device status"))?;
        info.lo_flags |= LO_FLAGS_PARTSCAN;
        info.set(d.fd())
            .map_err(|e| log_debug_errno!(e, "Failed to enable partscan on loop device"))?;
    }

    d.backing_file = Some(backing_file);
    d.backing_inode = st.st_ino;
    d.backing_devno = st.st_dev;
    log_debug!(
        "Successfully acquired {}, devno={}:{}, nr={}, diskseq={}",
        d.node,
        major(d.devno),
        minor(d.devno),
        d.nr.unwrap_or_default(),
        d.diskseq
    );
    Ok(Rc::new(d))
}

fn loop_flags_mangle(loop_flags: u32) -> u32 {
    let direct = match getenv_bool("SYSTEMD_LOOP_DIRECT_IO") {
        Ok(b) => b,
        Err(e) => {
            if e != Errno::ENXIO {
                log_debug_errno!(e, "Failed to parse $SYSTEMD_LOOP_DIRECT_IO, ignoring");
            }
            true
        }
    };
    if direct {
        loop_flags | LO_FLAGS_DIRECT_IO
    } else {
        loop_flags & !LO_FLAGS_DIRECT_IO
    }
}

/// `open_flags` is `O_RDONLY`, `O_RDWR`, or `None` to use the access mode of `fd`. With a `size` of
/// `u64::MAX` the rest of the file is used. A `sector_size` of 0 is that of the device, or 512 for a file, and
/// `u32::MAX` derives it from the partition table. `lock_op` is for flock(), `LOCK_UN` meaning no lock.
pub fn loop_device_make(
    fd: BorrowedFd,
    open_flags: Option<OFlag>,
    offset: u64,
    size: u64,
    sector_size: u32,
    loop_flags: u32,
    lock_op: i32,
) -> Result<Rc<LoopDevice>> {
    loop_device_make_internal(
        None,
        fd,
        open_flags,
        offset,
        size,
        sector_size,
        loop_flags_mangle(loop_flags),
        lock_op,
    )
}

/// Without `open_flags` the file is opened for writing if possible, and for reading otherwise. An empty `path` is
/// `dir_fd` itself.
pub fn loop_device_make_by_path_at(
    dir_fd: BorrowedFd,
    path: &str,
    open_flags: Option<OFlag>,
    sector_size: u32,
    loop_flags: u32,
    lock_op: i32,
) -> Result<Rc<LoopDevice>> {
    let loop_flags = loop_flags_mangle(loop_flags);
    let want_direct = loop_flags & LO_FLAGS_DIRECT_IO != 0;
    let basic_flags = OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;

    // Not all file systems know O_DIRECT.
    let try_open = |mode: OFlag| -> Result<(OwnedFd, bool)> {
        if want_direct && let Ok(fd) = xopenat(dir_fd, path, basic_flags | OFlag::O_DIRECT | mode) {
            return Ok((fd, true));
        }
        Ok((xopenat(dir_fd, path, basic_flags | mode)?, false))
    };

    let rdwr_flags = open_flags.unwrap_or(OFlag::O_RDWR);
    let (fd, direct, open_flags) = match try_open(rdwr_flags) {
        Ok((fd, direct)) => (fd, direct, rdwr_flags),
        Err(e) if open_flags.is_some() || !errno_is_fs_write_refused(e) => return Err(e),
        Err(e) => {
            // The first error says more than that of the second attempt.
            let Ok((fd, direct)) = try_open(OFlag::O_RDONLY) else {
                return Err(e);
            };
            (fd, direct, OFlag::O_RDONLY)
        }
    };

    log_debug!(
        "Opened {} in {} access mode{}, with O_DIRECT {}{}.",
        if path.is_empty() { "loop device" } else { path },
        if open_flags == OFlag::O_RDWR {
            "O_RDWR"
        } else {
            "O_RDONLY"
        },
        if open_flags != rdwr_flags {
            " (O_RDWR was requested but not allowed)"
        } else {
            ""
        },
        if direct { "enabled" } else { "disabled" },
        if direct != want_direct {
            " (O_DIRECT was requested but not supported)"
        } else {
            ""
        }
    );

    let path = is_fdcwd(dir_fd).then_some(path);
    loop_device_make_internal(
        path,
        fd.as_fd(),
        Some(open_flags),
        0,
        0,
        sector_size,
        loop_flags,
        lock_op,
    )
}

pub fn loop_device_make_by_path(
    path: &str,
    open_flags: Option<OFlag>,
    sector_size: u32,
    loop_flags: u32,
    lock_op: i32,
) -> Result<Rc<LoopDevice>> {
    loop_device_make_by_path_at(AT_FDCWD, path, open_flags, sector_size, loop_flags, lock_op)
}

/// Copies the file into memory first. Without `open_flags` the copy is writable.
pub fn loop_device_make_by_path_memory(
    path: &str,
    open_flags: Option<OFlag>,
    sector_size: u32,
    loop_flags: u32,
    lock_op: i32,
) -> Result<Rc<LoopDevice>> {
    let open_flags = open_flags.unwrap_or(OFlag::O_RDWR);
    let loop_flags = loop_flags & !LO_FLAGS_DIRECT_IO;
    let flags = OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY | OFlag::O_RDONLY;
    let fd = open(path, flags, Mode::empty())?;
    fd_verify_regular_or_block(fd.as_fd())?;
    let mfd = memfd_clone_fd(
        fd.as_fd(),
        &path_extract_filename(path)?,
        open_flags | OFlag::O_CLOEXEC,
    )?;
    drop(fd);
    loop_device_make_internal(
        None,
        mfd.as_fd(),
        Some(open_flags),
        0,
        0,
        sector_size,
        loop_flags,
        lock_op,
    )
}

impl Drop for LoopDevice {
    fn drop(&mut self) {
        // The lock on the control device comes first, by our protocol, and the device cannot be cleared while
        // there is another descriptor for it.
        self.lock_fd.take();

        // With the control device locked nobody picks the device as a free one while it is deleted.
        let ours = !self.is_foreign() && !self.relinquished.get();
        let mut control = None;
        if ours {
            match open_loop_control() {
                Err(e) => {
                    log_debug_errno!(
                        e,
                        "Failed to open loop control device, cannot remove loop device '{}', ignoring",
                        self.node
                    );
                }
                Ok(c) => {
                    if let Err(e) = flock(c.as_fd(), libc::LOCK_EX) {
                        log_debug_errno!(e, "Failed to lock loop control device, ignoring");
                    }
                    control = Some(c);
                }
            }
        }

        if let Some(fd) = self.fd.take() {
            if let Err(e) = fsync(&fd) {
                log_debug_errno!(e, "Failed to sync loop block device, ignoring");
            }
            if ours {
                // Synchronously: udev does not look at it while it is locked, and once this is done the partitions
                // are gone too.
                if let Err(e) = flock(fd.as_fd(), libc::LOCK_EX) {
                    log_debug_errno!(e, "Failed to lock loop block device, ignoring");
                }
                if let Err(e) =
                    block_device_remove_all_partitions(Some(&self.dev), Some(fd.as_fd()))
                {
                    log_debug_errno!(
                        e,
                        "Failed to remove partitions of loopback block device, ignoring"
                    );
                }
                if let Err(e) = ioctl_arg(fd.as_fd(), LOOP_CLR_FD, 0) {
                    log_debug_errno!(e, "Failed to clear loop device, ignoring");
                }
            }
        }

        if let (Some(control), Some(nr)) = (control, self.nr) {
            // Five seconds in total.
            let mut delay = 5 * USEC_PER_MSEC;
            for attempt in 1.. {
                let Err(e) = ioctl_arg(control.as_fd(), LOOP_CTL_REMOVE, nr.into()) else {
                    break;
                };
                if e != Errno::EBUSY || attempt > 38 {
                    log_debug_errno!(e, "Failed to remove device {}", strna(Some(&self.node)));
                    break;
                }
                if attempt % 5 == 0 {
                    log_debug!("Device is still busy after {attempt} attempts…");
                    delay *= 2;
                }
                let _ = usleep_safe(delay);
            }
        }
    }
}

/// The device outlives this object, until its last user is gone.
pub fn loop_device_relinquish(d: &LoopDevice) {
    d.relinquished.set(true);
}

pub fn loop_device_unrelinquish(d: &LoopDevice) {
    d.relinquished.set(false);
}

/// For a device that somebody else has set up, or that is not a loop device. It is not detached afterwards.
pub fn loop_device_open(dev: &Device, open_flags: OFlag, lock_op: i32) -> Result<Rc<LoopDevice>> {
    // Opened anew even if there is a descriptor, so that the access mode is right and O_DIRECT off.
    let fd = dev.open(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY | open_flags)?;
    let lock_fd = if lock_op & !libc::LOCK_NB != libc::LOCK_UN {
        Some(open_lock_fd(fd.as_fd(), lock_op)?)
    } else {
        None
    };

    let (mut nr, mut backing_file, mut backing_devno, mut backing_inode) = (None, None, 0, 0);
    if let Ok(info) = LoopInfo64::get(fd.as_fd()) {
        nr = Some(info.lo_number);
        backing_file = dev.sysattr_safe_string("loop/backing_file").ok();
        backing_devno = info.lo_device;
        backing_inode = info.lo_inode;
    }
    let diskseq = match fd_get_diskseq(fd.as_fd()) {
        Err(Errno::EOPNOTSUPP) => 0,
        r => r?,
    };
    let sector_size = blockdev_get_sector_size(fd.as_fd())?;
    let device_size = blockdev_get_device_size(fd.as_fd())?;

    Ok(Rc::new(LoopDevice {
        fd: Some(fd),
        lock_fd: RefCell::new(lock_fd),
        nr,
        devno: dev.devnum()?,
        node: dev.devname()?,
        dev: dev.clone(),
        backing_file,
        relinquished: Cell::new(true),
        created: false,
        backing_devno,
        backing_inode,
        diskseq,
        sector_size,
        device_size,
    }))
}

pub fn loop_device_open_from_fd(
    fd: BorrowedFd,
    open_flags: OFlag,
    lock_op: i32,
) -> Result<Rc<LoopDevice>> {
    loop_device_open(
        &block_device_new_from_fd(fd, BlockDeviceLookupFlags::empty())?,
        open_flags,
        lock_op,
    )
}

pub fn loop_device_open_from_path(
    path: &str,
    open_flags: OFlag,
    lock_op: i32,
) -> Result<Rc<LoopDevice>> {
    loop_device_open(
        &block_device_new_from_path(path, BlockDeviceLookupFlags::empty())?,
        open_flags,
        lock_op,
    )
}

/// For a device that is a partition rather than a loop device.
fn resize_partition(partition_fd: BorrowedFd, offset: u64, size: u64) -> Result {
    let st = fstat(partition_fd)?;
    let sysfs = format!("/sys/dev/block/{}:{}", major(st.st_rdev), minor(st.st_rdev));
    let partno = match read_one_line_file(&format!("{sysfs}/partition")) {
        Err(Errno::ENOENT) => return Err(Errno::ENOTTY),
        r => safe_atou64(&r?)?,
    };
    let current_offset = safe_atou64(&read_one_line_file(&format!("{sysfs}/start"))?)?
        .checked_mul(512)
        .ok_or(Errno::EINVAL)?;
    let current_size = blockdev_get_device_size(partition_fd)?;

    if size == u64::MAX && offset == u64::MAX || current_size == size && current_offset == offset {
        return Ok(());
    }

    let devno = parse_devnum(&read_one_line_file(&format!("{sysfs}/../dev"))?)?;
    let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    let (whole_fd, _) = device_open_from_devnum(libc::S_IFBLK, devno, flags)?;
    block_device_resize_partition(
        whole_fd.as_fd(),
        i32::try_from(partno).ok().ok_or(Errno::EINVAL)?,
        if offset == u64::MAX {
            current_offset
        } else {
            offset
        },
        if size == u64::MAX { current_size } else { size },
    )
}

/// Which part of the file this is: `lo_offset` and `lo_sizelimit` of LOOP_GET_STATUS64, where a size of 0 means all of
/// it. `ENOTTY` or `EINVAL` if this is another kind of device.
pub fn loop_device_get_range(d: &LoopDevice) -> Result<(u64, u64)> {
    let info = LoopInfo64::get(d.fd())?;
    Ok((info.lo_offset, info.lo_sizelimit))
}

/// `u64::MAX` leaves offset or size as they are.
pub fn loop_device_refresh_size(d: &LoopDevice, offset: u64, size: u64) -> Result {
    if d.is_foreign() {
        return resize_partition(d.fd(), offset, size);
    }
    let mut info = LoopInfo64::get(d.fd())?;
    if (size == u64::MAX || info.lo_sizelimit == size)
        && (offset == u64::MAX || info.lo_offset == offset)
    {
        return Ok(());
    }
    if size != u64::MAX {
        info.lo_sizelimit = size;
    }
    if offset != u64::MAX {
        info.lo_offset = offset;
    }
    info.set(d.fd())
}

pub fn loop_device_flock(d: &LoopDevice, operation: i32) -> Result {
    let mut lock_fd = d.lock_fd.borrow_mut();
    if operation & !libc::LOCK_NB == libc::LOCK_UN {
        *lock_fd = None;
        return Ok(());
    }
    match &*lock_fd {
        Some(fd) => flock(fd.as_fd(), operation),
        None => {
            *lock_fd = Some(open_lock_fd(d.fd(), operation)?);
            Ok(())
        }
    }
}

/// Dropping the device does this too, but does not tell of errors.
pub fn loop_device_sync(d: &LoopDevice) -> Result {
    fsync(d.fd())
}

/// Whether the setting was changed.
pub fn loop_device_set_autoclear(d: &LoopDevice, autoclear: bool) -> Result<bool> {
    if d.is_foreign() {
        return Ok(false);
    }
    let mut info = LoopInfo64::get(d.fd())?;
    if autoclear == (info.lo_flags & LO_FLAGS_AUTOCLEAR != 0) {
        return Ok(false);
    }
    info.lo_flags ^= LO_FLAGS_AUTOCLEAR;
    info.set(d.fd())?;
    Ok(true)
}

/// Sets the string that `/dev/disk/by-loop-ref/` is made from, and returns whether it was changed. It has no
/// meaning to the kernel, which knows the real name of the backing file.
pub fn loop_device_set_filename(d: &LoopDevice, name: Option<&str>) -> Result<bool> {
    let name = name.unwrap_or_default().as_bytes();
    let mut lo_file_name = [0; 64];
    if name.len() >= lo_file_name.len() {
        return Err(Errno::ENOBUFS);
    }
    lo_file_name[..name.len()].copy_from_slice(name);
    let mut info = LoopInfo64::get(d.fd())?;
    if info.lo_file_name.split(|b| *b == 0).next() == Some(name) {
        return Ok(false);
    }
    info.lo_file_name = lo_file_name;
    info.set(d.fd())?;
    Ok(true)
}
