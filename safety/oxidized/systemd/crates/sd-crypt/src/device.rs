//! Block devices, and files in their place.

use std::cell::{Cell, OnceCell};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{FileStat, Mode, fstat, major, minor, stat};
use nix::sys::uio::{pread, pwrite};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error};

const BLKROGET: libc::Ioctl = 0x125E;
const BLKSSZGET: libc::Ioctl = 0x1268;
const BLKIOMIN: libc::Ioctl = 0x1278;
const BLKIOOPT: libc::Ioctl = 0x1279;
const BLKALIGNOFF: libc::Ioctl = 0x127A;
const BLKPBSZGET: libc::Ioctl = 0x127B;
const BLKZEROOUT: libc::Ioctl = 0x127F;
const BLKDISCARD: libc::Ioctl = 0x1277;
const BLKGETSIZE64: libc::Ioctl = 0x8008_1272;
const BLKRAGET: libc::Ioctl = 0x1263;
const BLKRASET: libc::Ioctl = 0x1262;
const LOOP_CONFIGURE: libc::Ioctl = 0x4C0A;
const LOOP_SET_CAPACITY: libc::Ioctl = 0x4C07;
const LOOP_GET_STATUS64: libc::Ioctl = 0x4C05;
const LOOP_CTL_GET_FREE: libc::Ioctl = 0x4C82;
const LO_FLAGS_READ_ONLY: u32 = 1;
const LO_FLAGS_AUTOCLEAR: u32 = 4;

pub const SECTOR_SIZE: u64 = 512;

/// `ioctl()` with a structure or an integer of the type that the request is defined for.
fn ioctl_ptr<T>(fd: BorrowedFd<'_>, request: libc::Ioctl, arg: &mut T) -> Result<i32> {
    // SAFETY: callers pass the type that belongs to the request, and it outlives the call.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), request, std::ptr::from_mut(arg)) })
}

fn ioctl_arg(fd: BorrowedFd<'_>, request: libc::Ioctl, arg: libc::c_ulong) -> Result<i32> {
    // SAFETY: the requests this is used for take no pointer.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), request, arg) })
}

fn ioctl_int(fd: BorrowedFd<'_>, request: libc::Ioctl) -> Result<u32> {
    let mut v = 0u32;
    ioctl_ptr(fd, request, &mut v)?;
    Ok(v)
}

fn is_block(st: &FileStat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFBLK
}

/// The number of a block device, `ENOTBLK` if it is something else.
pub fn devnum_of(path: &str) -> Result<libc::dev_t> {
    let st = stat(path)?;
    if is_block(&st) {
        Ok(st.st_rdev)
    } else {
        Err(Errno::ENOTBLK)
    }
}

/// `struct loop_info64`
#[repr(C)]
struct LoopInfo {
    device: u64,
    inode: u64,
    rdevice: u64,
    offset: u64,
    sizelimit: u64,
    number: u32,
    encrypt_type: u32,
    encrypt_key_size: u32,
    flags: u32,
    file_name: [u8; 64],
    crypt_name: [u8; 64],
    encrypt_key: [u8; 32],
    init: [u64; 2],
}

impl LoopInfo {
    const EMPTY: Self = Self {
        device: 0,
        inode: 0,
        rdevice: 0,
        offset: 0,
        sizelimit: 0,
        number: 0,
        encrypt_type: 0,
        encrypt_key_size: 0,
        flags: 0,
        file_name: [0; 64],
        crypt_name: [0; 64],
        encrypt_key: [0; 32],
        init: [0; 2],
    };
}

/// `struct loop_config`
#[repr(C)]
struct LoopConfig {
    fd: u32,
    block_size: u32,
    info: LoopInfo,
    reserved: [u64; 8],
}

/// A loop device, which goes away when nobody has it open any more: neither we nor a table of the device mapper.
struct Loop {
    path: String,
    fd: OwnedFd,
}

impl Loop {
    fn attach(path: &str, file: BorrowedFd<'_>, readonly: bool, block_size: u32) -> Result<Self> {
        let cloexec = OFlag::O_CLOEXEC | OFlag::O_RDWR;
        let control = open("/dev/loop-control", cloexec, Mode::empty())?;
        let mut attempts = 64;
        loop {
            let nr = ioctl_arg(control.as_fd(), LOOP_CTL_GET_FREE, 0)?;
            let node = format!("/dev/loop{nr}");
            let mut config = LoopConfig {
                fd: file.as_raw_fd().cast_unsigned(),
                block_size,
                info: LoopInfo {
                    flags: LO_FLAGS_AUTOCLEAR | if readonly { LO_FLAGS_READ_ONLY } else { 0 },
                    ..LoopInfo::EMPTY
                },
                reserved: [0; 8],
            };
            let n = path.len().min(config.info.file_name.len() - 1);
            config.info.file_name[..n].copy_from_slice(&path.as_bytes()[..n]);
            let mode = if readonly {
                OFlag::O_RDONLY
            } else {
                OFlag::O_RDWR
            };
            let r = open(node.as_str(), mode | OFlag::O_CLOEXEC, Mode::empty())
                .and_then(|fd| ioctl_ptr(fd.as_fd(), LOOP_CONFIGURE, &mut config).map(|_| fd));
            match r {
                Ok(fd) => {
                    log_debug!("Attached {path} as {node} with blocks of {block_size} bytes.");
                    return Ok(Self { path: node, fd });
                }
                // Somebody else was faster, or the node is not there yet.
                Err(Errno::EBUSY | Errno::ENOENT | Errno::ENXIO) if attempts > 0 => attempts -= 1,
                Err(e) => return Err(e),
            }
        }
    }
}

/// The file that a loop device is for, if it is one.
pub fn loop_backing_file(fd: BorrowedFd<'_>) -> Option<String> {
    let mut info = LoopInfo::EMPTY;
    ioctl_ptr(fd, LOOP_GET_STATUS64, &mut info).ok()?;
    let end = info.file_name.iter().position(|b| *b == 0)?;
    str::from_utf8(&info.file_name[..end])
        .ok()
        .map(str::to_owned)
}

/// What there is to know about the way in which a device wants to be written.
#[derive(Clone, Copy, Debug)]
pub struct Topology {
    pub minimum_io: u32,
    pub optimal_io: u32,
    pub alignment_offset: u32,
}

/// What [`Device::usable()`] has found out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usable {
    /// In sectors, from the offset on
    pub size: u64,
    pub readonly: bool,
}

/// A device or file that has a header or data on it.
pub struct Device {
    path: String,
    looped: OnceCell<Loop>,
    /// For the loop device, if there is to be one
    loop_block_size: Cell<u32>,
}

impl Device {
    /// `ENOTBLK` if it is neither a block device nor a file.
    pub fn new(path: &str) -> Result<Rc<Self>> {
        let st = stat(path).map_err(|e| {
            log_error!("Device {path} does not exist or access denied.");
            if e == Errno::ENOENT {
                Errno::ENOTBLK
            } else {
                e
            }
        })?;
        if !is_block(&st) && st.st_mode & libc::S_IFMT != libc::S_IFREG {
            log_error!("Device {path} is not compatible.");
            return Err(Errno::ENOTBLK);
        }
        let device = Self {
            path: path.to_owned(),
            looped: OnceCell::new(),
            loop_block_size: Cell::new(512),
        };
        // To fail early if it is not accessible.
        device
            .open(OFlag::O_RDONLY)
            .inspect_err(|_e| log_error!("Cannot open device {path}."))?;
        Ok(Rc::new(device))
    }

    /// The loop device, once there is one.
    pub fn path(&self) -> &str {
        self.looped.get().map_or(&self.path, |l| &l.path)
    }

    /// Always the one that was asked for.
    pub fn given_path(&self) -> &str {
        &self.path
    }

    pub fn open(&self, mode: OFlag) -> Result<OwnedFd> {
        open(self.path(), mode | OFlag::O_CLOEXEC, Mode::empty())
    }

    pub fn is_block(&self) -> bool {
        stat(self.path()).is_ok_and(|st| is_block(&st))
    }

    pub fn devnum(&self) -> Result<libc::dev_t> {
        devnum_of(self.path())
    }

    /// As tables have it, `7:0`
    pub fn number(&self) -> Result<String> {
        let d = self.devnum()?;
        Ok(format!("{}:{}", major(d), minor(d)))
    }

    /// Whether both are the same device or file, whatever their paths say.
    pub fn is_same(&self, other: &Self) -> bool {
        // Two loop devices for one file are not the same, but the files are.
        let (Ok(a), Ok(b)) = (stat(self.given_path()), stat(other.given_path())) else {
            return false;
        };
        if is_block(&a) || is_block(&b) {
            is_block(&a) && is_block(&b) && a.st_rdev == b.st_rdev
        } else {
            a.st_dev == b.st_dev && a.st_ino == b.st_ino
        }
    }

    /// In bytes
    pub fn size(&self) -> Result<u64> {
        size_of_fd(self.open(OFlag::O_RDONLY)?.as_fd())
    }

    /// The smallest unit that can be written, 512 for files.
    pub fn block_size(&self) -> u32 {
        let fd = self.open(OFlag::O_RDONLY);
        fd.and_then(|fd| ioctl_int(fd.as_fd(), BLKSSZGET))
            .unwrap_or(512)
    }

    /// The unit that the disk itself works with. 512 if it does not say, which files never do.
    pub fn physical_block_size(&self) -> u32 {
        let fd = self.open(OFlag::O_RDONLY);
        fd.and_then(|fd| ioctl_int(fd.as_fd(), BLKPBSZGET))
            .unwrap_or(512)
    }

    /// Whether what is overwritten once may still be read by somebody with patience.
    pub fn is_rotational(&self) -> bool {
        let attribute = |suffix| {
            let d = self.devnum().ok()?;
            let path = format!("/sys/dev/block/{}:{}/{suffix}", major(d), minor(d));
            sd_basic::fileio::read_one_line_file(&path).ok()
        };
        // Partitions do not have a queue of their own.
        let value = attribute("queue/rotational").or_else(|| attribute("../queue/rotational"));
        value.as_deref() == Some("1")
    }

    /// `None` for files.
    pub fn topology(&self) -> Option<Topology> {
        let fd = self.open(OFlag::O_RDONLY).ok()?;
        Some(Topology {
            minimum_io: ioctl_int(fd.as_fd(), BLKIOMIN).ok()?,
            optimal_io: ioctl_int(fd.as_fd(), BLKIOOPT).ok()?,
            alignment_offset: ioctl_int(fd.as_fd(), BLKALIGNOFF).unwrap_or(0),
        })
    }

    /// Reads all of the buffer, `EIO` if the device ends before.
    pub fn read_at(&self, buffer: &mut [u8], offset: u64) -> Result {
        read_exact_at(self.open(OFlag::O_RDONLY)?.as_fd(), buffer, offset)
    }

    /// Writes all of the buffer, and returns when it is on the disk.
    pub fn write_at(&self, buffer: &[u8], offset: u64) -> Result {
        let fd = self.open(OFlag::O_RDWR)?;
        write_all_at(fd.as_fd(), buffer, offset)?;
        nix::unistd::fsync(&fd)
    }

    /// The size of the blocks that a loop device for this file would have, once it is needed. The kernel only takes some.
    pub fn set_loop_block_size(&self, size: u32) {
        if (512..=4096).contains(&size) && size.is_power_of_two() {
            self.loop_block_size.set(size);
        }
    }

    /// Gives a file a loop device, since the device mapper only takes block devices. Without effect if it is one already.
    pub fn make_block(&self) -> Result {
        if self.is_block() {
            return Ok(());
        }
        let (fd, readonly) = match self.open(OFlag::O_RDWR) {
            Ok(fd) => (fd, false),
            Err(Errno::EACCES | Errno::EROFS | Errno::EPERM | Errno::ETXTBSY) => {
                (self.open(OFlag::O_RDONLY)?, true)
            }
            Err(e) => return Err(e),
        };
        let size = self.loop_block_size.get();
        let l = Loop::attach(&self.path, fd.as_fd(), readonly, size).map_err(|e| {
            log_error!("Could not get a loop device for {}.", self.path);
            log_debug_errno!(e, "Failed to attach {}", self.path)
        })?;
        let _ = self.looped.set(l);
        Ok(())
    }

    /// Checks what a table would need: that nobody else uses it, if it is to be ours alone, and that it is large enough.
    /// The offset and the size are in sectors, and without a size it is all that there is.
    pub fn usable(&self, exclusive: bool, offset: u64, size: Option<u64>) -> Result<Usable> {
        let extra = if exclusive {
            OFlag::O_EXCL
        } else {
            OFlag::empty()
        };
        let opened = match self.open(OFlag::O_RDWR | extra) {
            Err(Errno::EROFS | Errno::EACCES) => {
                self.open(OFlag::O_RDONLY | extra).map(|fd| (fd, true))
            }
            r => r.map(|fd| (fd, false)),
        };
        let (fd, mut readonly) = opened.inspect_err(|e| {
            if *e == Errno::EBUSY {
                log_error!(
                    "Cannot use device {} which is in use (already mapped or mounted).",
                    self.path()
                );
            } else {
                log_error!("May not open {}.", self.path());
            }
        })?;
        readonly |= ioctl_int(fd.as_fd(), BLKROGET).is_ok_and(|v| v != 0);

        let real = size_of_fd(fd.as_fd())? / SECTOR_SIZE;
        if real <= offset {
            log_error!(
                "Requested offset is beyond real size of device {}.",
                self.given_path()
            );
            return Err(Errno::EINVAL);
        }
        match size {
            None => {}
            Some(0) => {
                log_error!("{} is empty.", self.path());
                return Err(Errno::ENOTBLK);
            }
            Some(size) if size > real - offset => {
                log_debug!(
                    "{} should have {size} sectors from {offset} on, but it has only {real} in all.",
                    self.path()
                );
                log_error!("Device {} is too small.", self.path());
                return Err(Errno::EINVAL);
            }
            Some(_) => {}
        }
        Ok(Usable {
            size: size.unwrap_or(real - offset),
            readonly,
        })
    }

    /// Overwrites a part with zeros, quickly if the device can do that itself.
    pub fn zero(&self, offset: u64, length: u64) -> Result {
        let fd = self.open(OFlag::O_RDWR)?;
        let mut range = [offset, length];
        if self.is_block() && ioctl_ptr(fd.as_fd(), BLKZEROOUT, &mut range).is_ok() {
            return Ok(());
        }
        let zeros = vec![0u8; 1 << 20];
        let mut done = 0;
        while done < length {
            let n = (length - done).min(zeros.len() as u64) as usize;
            write_all_at(fd.as_fd(), &zeros[..n], offset + done)?;
            done += n as u64;
        }
        nix::unistd::fsync(&fd)
    }

    pub fn discard(&self, offset: u64, length: u64) -> Result {
        let fd = self.open(OFlag::O_RDWR)?;
        ioctl_ptr(fd.as_fd(), BLKDISCARD, &mut [offset, length]).map(drop)
    }

    /// In sectors
    pub fn read_ahead(&self) -> Option<u64> {
        let fd = self.open(OFlag::O_RDONLY).ok()?;
        let mut v: libc::c_long = 0;
        ioctl_ptr(fd.as_fd(), BLKRAGET, &mut v).ok()?;
        u64::try_from(v).ok()
    }

    /// Has a stacked device read as far ahead as the one below it.
    pub fn at_least_read_ahead(&self, sectors: u64) {
        if self.read_ahead().is_some_and(|r| r < sectors)
            && let Ok(fd) = self.open(OFlag::O_RDONLY)
            && let Err(e) = ioctl_arg(fd.as_fd(), BLKRASET, sectors)
        {
            log_debug_errno!(
                e,
                "Failed to set the read-ahead of {}, ignoring",
                self.path()
            );
        }
    }

    /// Has a loop device look at the size of its file again.
    pub fn refresh_loop_size(&self) {
        if let Ok(fd) = self.open(OFlag::O_RDWR)
            && loop_backing_file(fd.as_fd()).is_some()
        {
            log_debug!("Trying to resize underlying loop device {}.", self.path());
            let _ = ioctl_arg(fd.as_fd(), LOOP_SET_CAPACITY, 0);
        }
    }

    /// Keeps the loop device while nobody else uses it yet.
    pub fn loop_fd(&self) -> Option<BorrowedFd<'_>> {
        self.looped.get().map(|l| l.fd.as_fd())
    }
}

pub fn size_of_fd(fd: BorrowedFd<'_>) -> Result<u64> {
    let st = fstat(fd)?;
    if is_block(&st) {
        let mut size = 0u64;
        ioctl_ptr(fd, BLKGETSIZE64, &mut size)?;
        return Ok(size);
    }
    u64::try_from(st.st_size).map_err(|_e| Errno::EINVAL)
}

pub fn read_exact_at(fd: BorrowedFd<'_>, buffer: &mut [u8], offset: u64) -> Result {
    let mut done = 0;
    while done < buffer.len() {
        let at = i64::try_from(offset + done as u64).map_err(|_e| Errno::EOVERFLOW)?;
        match pread(fd, &mut buffer[done..], at) {
            Ok(0) => return Err(Errno::EIO),
            Ok(n) => done += n,
            Err(Errno::EINTR) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn write_all_at(fd: BorrowedFd<'_>, buffer: &[u8], offset: u64) -> Result {
    let mut done = 0;
    while done < buffer.len() {
        let at = i64::try_from(offset + done as u64).map_err(|_e| Errno::EOVERFLOW)?;
        match pwrite(fd, &buffer[done..], at) {
            Ok(0) => return Err(Errno::ENOSPC),
            Ok(n) => done += n,
            Err(Errno::EINTR) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/device.rs"]
mod tests;
