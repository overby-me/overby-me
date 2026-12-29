//! `probe.c`: reading, the chains of probers, and their results.

use std::ops::Deref;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;
use std::rc::Rc;

use nix::fcntl::{FcntlArg, OFlag, PosixFadviseAdvice, fcntl, open, posix_fadvise};
use nix::sys::stat::{Mode, fstat, stat};
use nix::sys::uio::{pread, pwrite};
use nix::unistd::fsync;
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::parse_util::safe_atou64;
use sd_basic::{Errno, Result};

use crate::bytes::until_nul;
use crate::device::{self, Zone};
use crate::partitions::{self, PartitionFlags, PartitionList};
use crate::superblocks::{self, SuperblockFlags, Usage};
use crate::topology::{self, Topology};

const DEFAULT_SECTOR_SIZE: u32 = 512;
/// Like a floppy.
const TINY_MAX: u64 = 1440 * 1024;
/// Of one read.
const MAX_READ: u64 = 8 * 1024 * 1024;
/// Of all reads that are kept for whoever wants the same. Without a limit a directory that never ends takes all memory, and time.
const MAX_CACHED: usize = 32 * 1024 * 1024;
const MAX_BUFFERS: usize = 256;
/// What O_DIRECT wants of the memory.
const PAGE_SIZE: usize = 4096;

/// What a filter does with the types that it is given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    NotIn,
    OnlyIn,
}

/// The kinds of things to look for, in the order in which that is done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Chain {
    Superblocks,
    Topology,
    Partitions,
}

const CHAINS: [Chain; 3] = [Chain::Superblocks, Chain::Topology, Chain::Partitions];

#[derive(Default)]
pub(crate) struct ChainState {
    enabled: bool,
    /// The prober that had its turn last.
    pub idx: Option<usize>,
    /// Bits of the probers that are left out.
    pub filter: u128,
}

struct Value {
    name: &'static str,
    data: Vec<u8>,
    chain: Chain,
}

/// A part of the device in memory.
struct Buffer {
    /// Behind up to a page of padding
    data: Vec<u8>,
    padding: usize,
    /// On the device
    offset: u64,
}

impl Buffer {
    fn bytes(&self) -> &[u8] {
        &self.data[self.padding..]
    }

    fn end(&self) -> u64 {
        self.offset + self.bytes().len() as u64
    }

    fn covers(&self, offset: u64, end: u64) -> bool {
        self.offset <= offset && end <= self.end()
    }
}

/// What was read, and stays as it was.
#[derive(Clone)]
pub(crate) struct Bytes {
    buffer: Rc<Buffer>,
    start: usize,
    len: usize,
}

impl Deref for Bytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.buffer.bytes()[self.start..self.start + self.len]
    }
}

impl Bytes {
    /// More than what was asked for: all that happens to be in memory from `at` on.
    pub fn and_beyond(&self, at: usize) -> &[u8] {
        &self.buffer.bytes()[self.start + at..]
    }
}

enum Fd<'fd> {
    Borrowed(BorrowedFd<'fd>),
    Owned(OwnedFd),
}

/// How a magic string is found, and what a prober learns from it.
pub(crate) struct Magic {
    pub magic: &'static [u8],
    /// For the prober.
    pub hint: u32,
    /// The name of a hint that has the offset of the file system.
    pub offset_hint: Option<&'static str>,
    /// The place of the superblock in KiB, from the end if it is negative.
    pub kboff: i64,
    /// The place of the magic in it.
    pub sboff: u64,
    /// The number of a zone from whose start `kboff` counts, on a zoned device only.
    pub zone: Option<u64>,
}

impl Magic {
    pub const fn new(magic: &'static [u8], kboff: i64, sboff: u64) -> Self {
        Self {
            magic,
            hint: 0,
            offset_hint: None,
            kboff,
            sboff,
            zone: None,
        }
    }

    pub const fn with_hint(mut self, hint: u32) -> Self {
        self.hint = hint;
        self
    }
}

/// For probers that look for magic strings themselves.
pub(crate) static NO_MAGIC: Magic = Magic::new(b"", 0, 0);

/// `struct blkid_struct_probe`: a device, what to look for on it, and what was found.
pub struct Probe<'fd> {
    fd: Fd<'fd>,
    /// The part of the device to look at.
    pub(crate) off: u64,
    pub(crate) size: u64,
    io_size: u64,
    pub(crate) devno: libc::dev_t,
    disk_devno: Option<libc::dev_t>,
    sector_size: u32,
    mode: libc::mode_t,
    pub(crate) zone_size: u64,

    pub(crate) tiny: bool,
    pub(crate) cdrom: bool,
    /// Belongs to a volume manager, so nothing is looked for.
    pub(crate) noscan: bool,
    /// There is something in a buffer that is not on the device.
    modified: bool,
    opal_locked: Option<bool>,
    pub(crate) safeprobe: bool,
    pub(crate) ignore_partitions: bool,

    /// An area that is empty since the file system was made: offset, size and who said that.
    wiped: Option<(u64, u64, Chain)>,
    buffers: Vec<Rc<Buffer>>,
    hints: Hints,
    chains: [ChainState; 3],
    pub(crate) superblock_flags: SuperblockFlags,
    pub(crate) partition_flags: PartitionFlags,
    pub(crate) chain: Option<Chain>,
    /// The result will be a structure and not values.
    pub(crate) binary: bool,
    values: Vec<Value>,
    disk_probe: Option<Box<Probe<'static>>>,
}

/// What the caller knows about the device. Only `session_offset` has a meaning, which is where the last session of a disc starts.
#[derive(Default)]
pub struct Hints(Vec<(String, u64)>);

impl Hints {
    /// `NAME=NUMBER`, or just a name, which means 0.
    pub fn add(&mut self, hint: &str) -> Result {
        let Some((name, value)) = hint.split_once('=') else {
            self.set(hint, 0);
            return Ok(());
        };
        let quoted = |q| value.strip_prefix(q)?.rsplit_once(q).map(|(v, _)| v);
        let value = match value.chars().next() {
            Some(q @ ('"' | '\'')) => quoted(q).ok_or(Errno::EINVAL)?,
            _ => value,
        };
        let digits = value.trim_ascii_start();
        let (digits, negative) = match digits.strip_prefix('-') {
            Some(d) => (d, true),
            None => (digits.strip_prefix('+').unwrap_or(digits), false),
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Errno::EINVAL);
        }
        let value: u64 = digits.parse().or(Err(Errno::ERANGE))?;
        self.set(
            name,
            if negative {
                value.wrapping_neg()
            } else {
                value
            },
        );
        Ok(())
    }

    fn set(&mut self, name: &str, value: u64) {
        match self.0.iter_mut().find(|h| h.0 == name) {
            Some(hint) => hint.1 = value,
            None => self.0.push((name.to_owned(), value)),
        }
    }

    fn get(&self, name: &str) -> Option<u64> {
        self.0.iter().find(|h| h.0 == name).map(|h| h.1)
    }
}

impl<'fd> Probe<'fd> {
    /// For the part of `size` bytes from `offset` on, or if `size` is 0 all from there on. At first only superblocks are enabled.
    ///
    /// `EINVAL` if there is less than that, and for anything but block devices, files and UBI volumes. `ENOMEDIUM` for an empty
    /// drive.
    pub fn new(fd: BorrowedFd<'fd>, offset: u64, size: u64) -> Result<Self> {
        Self::with_hints(fd, offset, size, Hints::default())
    }

    pub fn with_hints(fd: BorrowedFd<'fd>, offset: u64, size: u64, hints: Hints) -> Result<Self> {
        Self::open(Fd::Borrowed(fd), offset, size, hints)
    }

    /// Keeps the device open for itself. `EINVAL` for a part of a volume of LVM, which could not be removed meanwhile.
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let st = stat(path)?;
        if st.st_mode & libc::S_IFMT == libc::S_IFBLK && device::dm_use(st.st_rdev).hidden {
            return Err(Errno::EINVAL);
        }
        Self::open(
            Fd::Owned(device::open_device(path)?),
            0,
            0,
            Hints::default(),
        )
    }

    fn open(fd: Fd<'fd>, offset: u64, size: u64, hints: Hints) -> Result<Self> {
        let mut chains: [ChainState; 3] = Default::default();
        chains[Chain::Superblocks as usize].enabled = true;
        let mut probe = Self {
            fd,
            off: offset,
            size: 0,
            io_size: DEFAULT_SECTOR_SIZE.into(),
            devno: 0,
            disk_devno: None,
            sector_size: 0,
            mode: 0,
            zone_size: 0,
            tiny: false,
            cdrom: false,
            noscan: false,
            modified: false,
            opal_locked: None,
            safeprobe: false,
            ignore_partitions: false,
            wiped: None,
            buffers: Vec::new(),
            hints,
            chains,
            superblock_flags: SuperblockFlags::default(),
            partition_flags: PartitionFlags::empty(),
            chain: None,
            binary: false,
            values: Vec::new(),
            disk_probe: None,
        };
        probe.look_at_device(size)?;
        Ok(probe)
    }

    fn look_at_device(&mut self, size: u64) -> Result {
        // Reads are few and far between.
        let _ = posix_fadvise(self.fd(), 0, 0, PosixFadviseAdvice::POSIX_FADV_RANDOM);
        let st = fstat(self.fd())?;
        let kind = st.st_mode & libc::S_IFMT;
        let device_size = match kind {
            libc::S_IFBLK => {
                let mut size = 0u64;
                device::ioctl_ptr(self.fd(), device::BLKGETSIZE64, &mut size)?;
                size
            }
            libc::S_IFREG => u64::try_from(st.st_size).or(Err(Errno::EINVAL))?,
            // The size of a UBI volume is not known.
            libc::S_IFCHR
                if device::chrdev_name(st.st_rdev).is_some_and(|n| n.starts_with("ubi")) =>
            {
                1
            }
            _ => return Err(Errno::EINVAL),
        };
        self.mode = st.st_mode;
        if kind != libc::S_IFREG {
            self.devno = st.st_rdev;
        }
        // Behind the end the difference wraps around, and the sum with it, so that this is no error.
        self.size = if size == 0 {
            device_size.wrapping_sub(self.off)
        } else {
            size
        };
        if self.off.wrapping_add(self.size) > device_size {
            return Err(Errno::EINVAL);
        }
        self.tiny = self.size <= TINY_MAX && kind != libc::S_IFCHR;
        if kind == libc::S_IFBLK {
            self.look_at_block_device()?;
        }
        Ok(())
    }

    fn look_at_block_device(&mut self) -> Result {
        if device::is_floppy(self.fd()) {
            let flags = OFlag::from_bits_truncate(fcntl(self.fd(), FcntlArg::F_GETFL)?);
            if flags.contains(OFlag::O_NONBLOCK) {
                let path = format!(
                    "/proc/self/fd/{}",
                    std::os::fd::AsRawFd::as_raw_fd(&self.fd())
                );
                let flags = (flags - OFlag::O_NONBLOCK) | OFlag::O_CLOEXEC;
                self.fd = Fd::Owned(open(path.as_str(), flags, Mode::empty())?);
            }
            return Ok(());
        }
        let dm = device::dm_use(self.devno);
        if dm.private {
            self.noscan = true;
        } else if !self.tiny && !dm.is_dm && self.is_wholedisk() {
            self.look_at_cdrom()?;
        }
        let mut zone_sectors = 0u32;
        if device::ioctl_ptr(self.fd(), device::BLKGETZONESZ, &mut zone_sectors).is_ok() {
            self.zone_size = u64::from(zone_sectors) << 9;
        }
        if !self.tiny {
            self.io_size = [device::BLKIOOPT, device::BLKIOMIN, device::BLKBSZGET]
                .into_iter()
                .find_map(|request| {
                    // The last one writes a size_t.
                    let mut size = [0u32; 2];
                    device::ioctl_ptr(self.fd(), request, &mut size).ok()?;
                    let size = size[0];
                    (size.is_power_of_two() && size >= DEFAULT_SECTOR_SIZE).then_some(size)
                })
                .map_or(DEFAULT_SECTOR_SIZE, |size| size.min(1 << 16))
                .into();
        }
        Ok(())
    }

    fn look_at_cdrom(&mut self) -> Result {
        const CDSL_CURRENT: libc::c_ulong = i32::MAX as libc::c_ulong;
        const CDS_NO_DISC: i32 = 1;
        const CDS_TRAY_OPEN: i32 = 2;
        const CDROM_LBA: u8 = 1;

        if device::ioctl_arg(self.fd(), device::CDROM_GET_CAPABILITY, 0).is_ok() {
            if let Ok(CDS_NO_DISC | CDS_TRAY_OPEN) =
                device::ioctl_arg(self.fd(), device::CDROM_DRIVE_STATUS, CDSL_CURRENT)
            {
                return Err(Errno::ENOMEDIUM);
            }
            self.cdrom = true;
        }
        // pktcdvd only has this one.
        let mut last_written: libc::c_long = 0;
        match device::ioctl_ptr(self.fd(), device::CDROM_LAST_WRITTEN, &mut last_written) {
            Ok(0) => self.cdrom = true,
            Err(Errno::ENOMEDIUM) => return Err(Errno::ENOMEDIUM),
            _ => {}
        }
        if !self.cdrom {
            return Ok(());
        }
        self.correct_cdrom_size(last_written as u64);
        if self.off == 0 && self.hints.get("session_offset").is_none() {
            // `struct cdrom_multisession`: address, "xa" flag, and format of the address
            let mut session = [0u8; 8];
            session[5] = CDROM_LBA;
            if device::ioctl_ptr(self.fd(), device::CDROMMULTISESSION, &mut session) == Ok(0)
                && session[4] != 0
            {
                let [a, b, c, d, ..] = session;
                let block = i32::from_ne_bytes([a, b, c, d]);
                self.hints
                    .set("session_offset", block.wrapping_shl(11) as u64);
            }
        }
        Ok(())
    }

    /// The kernel says that a disc is larger than what can be read of it.
    fn correct_cdrom_size(&mut self, last_written: u64) {
        let mut sectors = self.size >> 9;
        if last_written != 0 {
            sectors = sectors.min(last_written.wrapping_add(1).wrapping_shl(2));
        }
        if sectors < 12 {
            return;
        }
        let readable = |sector: &u64| {
            let mut buf = [0; 512];
            pread(self.fd(), &mut buf, (sector * 512) as libc::off_t) == Ok(buf.len())
        };
        let unreadable = (sectors - 12..sectors).find(|n| !readable(n));
        if let Some(sector) = unreadable {
            self.size = sector << 9;
        }
    }

    pub(crate) fn fd(&self) -> BorrowedFd<'_> {
        match &self.fd {
            Fd::Borrowed(fd) => *fd,
            Fd::Owned(fd) => fd.as_fd(),
        }
    }

    pub(crate) fn is_regular_file(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFREG
    }

    pub(crate) fn is_block_device(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFBLK
    }

    pub(crate) fn is_character_device(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFCHR
    }

    /// Of the part that is looked at, in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn sector_size(&mut self) -> u32 {
        if self.sector_size == 0 {
            let mut size = 0i32;
            let known = self.is_block_device()
                && device::ioctl_ptr(self.fd(), device::BLKSSZGET, &mut size).is_ok();
            self.sector_size = u32::try_from(size)
                .ok()
                .filter(|size| known && *size != 0)
                .unwrap_or(DEFAULT_SECTOR_SIZE);
        }
        self.sector_size
    }

    /// For images of a device whose sectors do not have 512 bytes.
    pub fn set_sector_size(&mut self, size: u32) {
        self.sector_size = size;
    }

    /// The device number of the disk, for a partition.
    pub(crate) fn wholedisk_devno(&mut self) -> Option<libc::dev_t> {
        if self.disk_devno.is_none() && self.devno != 0 {
            self.disk_devno = device::devno_to_wholedisk(self.devno);
        }
        self.disk_devno
    }

    /// `false` for a file as well.
    pub fn is_wholedisk(&mut self) -> bool {
        self.devno != 0 && self.wholedisk_devno() == Some(self.devno)
    }

    /// The other probe is for the disk that this partition is on. `None` if this is no partition.
    pub(crate) fn wholedisk_probe(&mut self) -> Option<&mut Probe<'static>> {
        if self.is_wholedisk() {
            return None;
        }
        if self.disk_probe.is_none() {
            let path = device::devno_to_path(self.wholedisk_devno()?)?;
            let mut probe = Probe::from_path(&path).ok()?;
            probe.partition_flags = self.partition_flags & PartitionFlags::FORCE_GPT;
            self.disk_probe = Some(Box::new(probe));
        }
        self.disk_probe.as_deref_mut()
    }

    /// By the drive itself, so that most of it cannot be read.
    pub(crate) fn is_opal_locked(&mut self) -> bool {
        if self.opal_locked.is_none() {
            self.opal_locked = Some(device::is_opal_locked(self.fd()));
        }
        self.opal_locked == Some(true)
    }

    fn read(&mut self, offset: u64, len: u64) -> Result<Option<Rc<Buffer>>> {
        let Ok(at) = libc::off_t::try_from(offset) else {
            return Ok(None);
        };
        let len = len as usize;
        let mut data = vec![0; len + PAGE_SIZE];
        let padding = data.as_ptr().align_offset(PAGE_SIZE).min(PAGE_SIZE);
        data.truncate(padding + len);
        match pread(self.fd(), &mut data[padding..], at) {
            Ok(n) if n == len => Ok(Some(Rc::new(Buffer {
                data,
                padding,
                offset,
            }))),
            Ok(_) => Ok(None),
            // Discs may have audio as well, which cannot be read.
            Err(_) if self.cdrom || self.is_opal_locked() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `len` bytes from the part of the device that is looked at. `None` if that is outside of it, or not readable for a good
    /// reason.
    pub(crate) fn buffer(&mut self, off: u64, len: u64) -> Result<Option<Bytes>> {
        let io_size = self.io_size;
        let bias = off % io_size;
        let off = off - bias;
        let (Some(mut aligned), Some(real_off)) =
            (len.checked_add(bias), self.off.checked_add(off))
        else {
            return Ok(None);
        };
        if len == 0 || aligned > MAX_READ {
            return Ok(None);
        }
        let up = aligned.next_multiple_of(io_size);
        if real_off.checked_add(up).is_none_or(|end| end <= self.size) {
            aligned = up;
        }
        let Some(end) = real_off.checked_add(aligned) else {
            return Ok(None);
        };
        // The sum wraps around if the area starts behind the end of the device.
        let area_end = self.off.wrapping_add(self.size);
        let inside = off <= self.size && aligned <= self.size && end <= area_end;
        if !self.is_character_device() && !inside {
            return Ok(None);
        }

        let mut newest_first = self.buffers.iter().rev();
        let known = newest_first.find(|b| b.covers(real_off, end));
        let buffer = if let Some(b) = known {
            Rc::clone(b)
        } else {
            let Some(b) = self.read(real_off, aligned)? else {
                return Ok(None);
            };
            self.buffers.retain(|x| !b.covers(x.offset, x.end()));
            self.buffers.push(Rc::clone(&b));
            let cached: usize = self.buffers.iter().map(|b| b.bytes().len()).sum();
            let too_much = cached > MAX_CACHED || self.buffers.len() > MAX_BUFFERS;
            if too_much && !self.modified {
                self.buffers.remove(0);
            }
            b
        };
        let start = (real_off - buffer.offset + bias) as usize;
        Ok(Some(Bytes {
            buffer,
            start,
            len: len as usize,
        }))
    }

    pub(crate) fn forget_buffers(&mut self) {
        self.buffers.clear();
        self.modified = false;
    }

    /// The same past the cache of the kernel, for what is written there while it is mounted.
    pub(crate) fn buffer_direct(&mut self, off: u64, len: u64) -> Result<Option<Bytes>> {
        let flags = OFlag::from_bits_retain(fcntl(self.fd(), FcntlArg::F_GETFL).unwrap_or(0));
        if fcntl(self.fd(), FcntlArg::F_SETFL(flags | OFlag::O_DIRECT)).is_err() {
            return Ok(None);
        }
        let result = self.buffer(off, len);
        let _ = fcntl(self.fd(), FcntlArg::F_SETFL(flags));
        result
    }

    pub(crate) fn sector(&mut self, sector: u64) -> Result<Option<Bytes>> {
        match sector.checked_mul(512) {
            Some(off) => self.buffer(off, 512),
            None => Ok(None),
        }
    }

    /// Where the superblock is that `mag` belongs to, without the hint.
    pub(crate) fn magic_offset(&self, mag: &Magic) -> u64 {
        if mag.kboff >= 0 {
            (mag.kboff as u64) << 10
        } else {
            self.size.wrapping_sub(mag.kboff.unsigned_abs() << 10)
        }
    }

    /// The first `len` bytes of the superblock that `mag` belongs to.
    pub(crate) fn superblock(&mut self, mag: &Magic, len: u64) -> Result<Option<Bytes>> {
        let hint = mag.offset_hint.filter(|_| mag.kboff >= 0);
        let hint = hint.and_then(|name| self.hints.get(name)).unwrap_or(0);
        self.buffer(self.magic_offset(mag).wrapping_add(hint), len)
    }

    /// `blkid_probe_get_idmag()`: the first magic string that is there, and its offset.
    pub(crate) fn find_magic(
        &mut self,
        magics: &'static [Magic],
    ) -> Result<Option<(u64, &'static Magic)>> {
        for mag in magics {
            if mag.zone.is_some() && self.zone_size == 0 {
                continue;
            }
            let hint = mag
                .offset_hint
                .and_then(|name| self.hints.get(name))
                .unwrap_or(0);
            let zone = mag.zone.map_or(0, |n| (n * self.zone_size) as i64 >> 10);
            let kboff = zone + mag.kboff;
            let start = if kboff >= 0 {
                hint.wrapping_add((kboff as u64) << 10)
            } else {
                self.size.wrapping_sub(kboff.unsigned_abs() << 10)
            };
            let off = start.wrapping_add(mag.sboff);
            if let Some(b) = self.buffer(off, mag.magic.len() as u64)?
                && *b == *mag.magic
            {
                return Ok(Some((off, mag)));
            }
        }
        Ok(None)
    }

    /// Hides bytes from whoever reads them next, without writing to the device.
    fn hide_range(&mut self, off: u64, len: u64) {
        let Some(start) = self.off.checked_add(off) else {
            return;
        };
        let Some(end) = start.checked_add(len) else {
            return;
        };
        for buffer in &mut self.buffers {
            if buffer.covers(start, end)
                && let Some(b) = Rc::get_mut(buffer)
            {
                let at = b.padding + (start - b.offset) as usize;
                b.data[at..at + len as usize].fill(0);
                self.modified = true;
            }
        }
    }

    pub(crate) fn hint(&self, name: &str) -> Option<u64> {
        self.hints.get(name)
    }

    pub(crate) fn chain_state(&mut self, chain: Chain) -> &mut ChainState {
        &mut self.chains[chain as usize]
    }

    pub fn enable_superblocks(&mut self, enable: bool) {
        self.chain_state(Chain::Superblocks).enabled = enable;
    }

    pub fn enable_topology(&mut self, enable: bool) {
        self.chain_state(Chain::Topology).enabled = enable;
    }

    pub fn enable_partitions(&mut self, enable: bool) {
        self.chain_state(Chain::Partitions).enabled = enable;
    }

    pub fn set_superblock_flags(&mut self, flags: SuperblockFlags) {
        self.superblock_flags = flags;
    }

    pub fn set_partition_flags(&mut self, flags: PartitionFlags) {
        self.partition_flags = flags;
    }

    /// A new filter takes the place of the last one, and probing starts from the first type again.
    fn set_filter(&mut self, chain: Chain, filter: Filter, given: u128) {
        let state = self.chain_state(chain);
        state.idx = None;
        state.filter = match filter {
            Filter::NotIn => given,
            Filter::OnlyIn => !given,
        };
        self.chain = None;
    }

    /// Names that are not known are ignored.
    pub fn filter_superblocks_type(&mut self, filter: Filter, names: &[&str]) {
        let given = superblocks::select(|id| names.contains(&id.name));
        self.set_filter(Chain::Superblocks, filter, given);
    }

    pub fn filter_superblocks_usage(&mut self, filter: Filter, usage: Usage) {
        let given = superblocks::select(|id| usage.intersects(id.usage));
        self.set_filter(Chain::Superblocks, filter, given);
    }

    pub fn filter_partitions_type(&mut self, filter: Filter, names: &[&str]) {
        let given = partitions::select(|id| names.contains(&id.name));
        self.set_filter(Chain::Partitions, filter, given);
    }

    fn start(&mut self) {
        self.chain = None;
        (self.safeprobe, self.ignore_partitions) = (false, false);
        self.wiped = None;
    }

    fn probe_chain(&mut self, chain: Chain) -> Result<bool> {
        match chain {
            Chain::Superblocks => superblocks::probe(self),
            Chain::Topology => topology::probe(self),
            Chain::Partitions => partitions::probe(self),
        }
    }

    /// Looks for the next thing, and returns whether there was one. Its values take the place of the last ones.
    pub fn do_probe(&mut self) -> Result<bool> {
        if self.noscan {
            return Ok(false);
        }
        loop {
            let chain = match self.chain {
                None => {
                    self.start();
                    Chain::Superblocks
                }
                Some(chain) => {
                    let count = match chain {
                        Chain::Superblocks => superblocks::COUNT,
                        Chain::Topology => topology::COUNT,
                        Chain::Partitions => partitions::COUNT,
                    };
                    let state = self.chain_state(chain);
                    let done =
                        !state.enabled || state.idx.is_none() || state.idx == Some(count - 1);
                    if !done {
                        chain
                    } else if let Some(next) = CHAINS.get(chain as usize + 1) {
                        *next
                    } else {
                        self.start();
                        return Ok(false);
                    }
                }
            };
            self.chain = Some(chain);
            self.binary = false;
            if !self.chain_state(chain).enabled {
                continue;
            }
            if self.probe_chain(chain)? {
                return Ok(true);
            }
        }
    }

    fn probe_all(&mut self, probe: impl Fn(&mut Self, Chain) -> Result<bool>) -> Result<bool> {
        let mut found = false;
        for chain in CHAINS {
            self.chain = Some(chain);
            self.binary = false;
            if !self.chain_state(chain).enabled {
                continue;
            }
            self.chain_state(chain).idx = None;
            let result = probe(self, chain);
            self.chain_state(chain).idx = None;
            match result {
                Ok(r) => found |= r,
                Err(e) => {
                    self.start();
                    return Err(e);
                }
            }
        }
        self.start();
        Ok(found)
    }

    /// Takes the first result of each kind, and returns whether anything was found.
    pub fn do_fullprobe(&mut self) -> Result<bool> {
        if self.noscan {
            return Ok(false);
        }
        self.start();
        self.probe_all(Self::probe_chain)
    }

    /// The same, but makes sure that there are no others: `EUCLEAN` if several file systems are there that exclude each other.
    ///
    /// The library of util-linux 2.42 returns that as an error without a number, against its own documentation.
    pub fn do_safeprobe(&mut self) -> Result<bool> {
        if self.noscan {
            return Ok(false);
        }
        self.start();
        self.safeprobe = true;
        self.probe_all(|p, chain| match chain {
            Chain::Superblocks => superblocks::safeprobe(p),
            _ => p.probe_chain(chain),
        })
    }

    /// Erases the magic string of what [`Self::do_probe`] found last, so that the next call finds what is behind it. This needs a
    /// descriptor for writing, and the flags for magic strings. A dry run only hides it from this probe.
    pub fn do_wipe(&mut self, dry_run: bool) -> Result {
        let (offset, magic) = match self.chain {
            Some(Chain::Superblocks) => ("SBMAGIC_OFFSET", "SBMAGIC"),
            Some(Chain::Partitions) => ("PTMAGIC_OFFSET", "PTMAGIC"),
            Some(Chain::Topology) => return Ok(()),
            None => return Err(Errno::EINVAL),
        };
        let (Some(offset), Some(magic)) = (self.lookup_value(offset), self.lookup_value(magic))
        else {
            return Ok(());
        };
        let len = magic.len() as u64;
        let offset: u64 = str::from_utf8(offset)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or(Errno::EIO)?;
        if dry_run {
            self.hide_range(offset, len);
        } else {
            self.erase(self.off.checked_add(offset).ok_or(Errno::EFBIG)?, len)?;
            self.modified = false;
        }
        self.step_back();
        Ok(())
    }

    /// At an offset of the device
    fn erase(&self, offset: u64, len: u64) -> Result {
        if self.zone_size != 0 {
            let zone = offset - offset % self.zone_size;
            let [Zone { conventional, .. }] = device::zones(self.fd(), zone >> 9)?;
            if !conventional {
                return device::reset_zone(self.fd(), zone >> 9, self.zone_size >> 9);
            }
        }
        let zeros = vec![0; len as usize];
        let mut done = 0;
        while done < zeros.len() {
            let at = libc::off_t::try_from(offset + done as u64).or(Err(Errno::EFBIG))?;
            match pwrite(self.fd(), &zeros[done..], at) {
                Ok(0) => return Err(Errno::EIO),
                Ok(n) => done += n,
                Err(Errno::EINTR | Errno::EAGAIN) => {}
                Err(e) => return Err(e),
            }
        }
        fsync(self.fd())
    }

    /// Lets the prober that found something last have another look.
    fn step_back(&mut self) {
        let Some(chain) = self.chain else { return };
        if !self.modified {
            self.buffers.clear();
        }
        let state = self.chain_state(chain);
        state.idx = state.idx.and_then(|idx| idx.checked_sub(1));
        if state.idx.is_none() {
            // do_probe() goes on to the next chain from one that has not begun.
            self.chain = (chain == Chain::Partitions).then_some(Chain::Topology);
        }
    }

    /// The entries of the partition table, and of those within partitions. `None` if there is no table that is known.
    pub fn partitions(&mut self) -> Result<Option<PartitionList>> {
        self.with_binary(Chain::Partitions, partitions::read)
    }

    /// `None` for anything but a block device.
    pub fn topology(&mut self) -> Option<Topology> {
        self.with_binary(Chain::Topology, topology::read)
    }

    /// Leaves everything as it is that [`Self::do_probe`] needs to go on, but for the place in this chain.
    pub(crate) fn with_binary<T>(&mut self, chain: Chain, read: impl Fn(&mut Self) -> T) -> T {
        let saved = (self.chain, self.binary, self.ignore_partitions);
        (self.chain, self.binary, self.ignore_partitions) = (Some(chain), true, false);
        self.chain_state(chain).idx = None;
        let result = read(self);
        self.chain_state(chain).idx = None;
        (self.chain, self.binary, self.ignore_partitions) = saved;
        result
    }

    /// Runs `f` with nothing known to be wiped.
    pub(crate) fn without_wiped<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let wiped = self.wiped.take();
        let result = f(self);
        self.wiped = wiped;
        result
    }

    /// Runs `f` on another part of the device.
    pub(crate) fn within<T>(&mut self, off: u64, size: u64, f: impl FnOnce(&mut Self) -> T) -> T {
        let saved = (self.off, self.size, self.tiny);
        (self.off, self.size) = (off, size);
        self.tiny = size <= TINY_MAX && !self.is_character_device();
        let result = f(self);
        (self.off, self.size, self.tiny) = saved;
        result
    }

    /// Says that `size` bytes from `off` on are empty since the file system was made: what is found there is newer.
    pub(crate) fn set_wiped(&mut self, off: u64, size: u64) {
        if let Some(chain) = self.chain
            && self.chains[chain as usize].idx.is_some()
        {
            self.wiped = Some((off, size, chain));
        }
    }

    pub(crate) fn has_wiped(&self) -> bool {
        self.wiped.is_some()
    }

    /// Something was found there. If that place was wiped before, whoever did that is gone, and so is what was found of it.
    pub(crate) fn use_wiped(&mut self, off: u64, size: u64) {
        if let Some((start, len, chain)) = self.wiped
            && start <= off
            && off + size <= start + len
        {
            self.wiped = None;
            self.reset_values(chain);
        }
    }

    pub(crate) fn reset_values(&mut self, chain: Chain) {
        self.values.retain(|v| v.chain != chain);
    }

    /// Takes the values of one chain out, for [`Self::restore_values`].
    pub(crate) fn save_values(&mut self, chain: Chain) -> SavedValues {
        SavedValues(self.values.extract_if(.., |v| v.chain == chain).collect())
    }

    pub(crate) fn restore_values(&mut self, values: SavedValues) {
        self.values.splice(0..0, values.0);
    }

    pub(crate) fn set_value(&mut self, name: &'static str, data: impl Into<Vec<u8>>) {
        if let Some(chain) = self.chain {
            let data = data.into();
            self.values.push(Value { name, data, chain });
        }
    }

    /// The place and the text of a magic string, for [`Self::do_wipe`].
    pub(crate) fn set_magic(&mut self, offset: u64, magic: &[u8]) {
        if magic.is_empty() || self.binary {
            return;
        }
        let names = match self.chain {
            Some(Chain::Superblocks) if self.superblock_flags.contains(SuperblockFlags::MAGIC) => {
                ["SBMAGIC", "SBMAGIC_OFFSET"]
            }
            Some(Chain::Partitions) if self.partition_flags.contains(PartitionFlags::MAGIC) => {
                ["PTMAGIC", "PTMAGIC_OFFSET"]
            }
            _ => return,
        };
        self.set_value(names[0], magic);
        self.set_value(names[1], offset.to_string());
    }

    /// Whether a checksum is right, or wrong ones are welcome.
    pub(crate) fn verify_checksum<T: Copy + PartialEq>(&mut self, sum: T, expected: T) -> bool {
        if sum == expected {
            return true;
        }
        let accept = self.chain == Some(Chain::Superblocks)
            && self.superblock_flags.contains(SuperblockFlags::BADCSUM);
        if accept {
            self.set_value("SBBADCSUM", "1");
        }
        accept
    }

    /// Names and values of everything that was found. Those of magic strings, and the ones with `_RAW` in their names, are not
    /// always text. The others are what the file system has, which is not always UTF-8.
    pub fn values(&self) -> impl Iterator<Item = (&'static str, &[u8])> {
        self.values.iter().map(|v| (v.name, v.data.as_slice()))
    }

    pub fn lookup_value(&self, name: &str) -> Option<&[u8]> {
        self.values().find(|v| v.0 == name).map(|v| v.1)
    }

    /// A value as a UUID. `ENXIO` if there is none.
    pub fn lookup_id128(&self, name: &str) -> Result<Id128> {
        sd_id128_from_string(&self.lookup_text(name).ok_or(Errno::ENXIO)?)
    }

    /// `ENXIO` if there is none.
    pub fn lookup_u64(&self, name: &str) -> Result<u64> {
        safe_atou64(&self.lookup_text(name).ok_or(Errno::ENXIO)?)
    }

    /// A value up to the first NUL
    pub fn lookup_text(&self, name: &str) -> Option<String> {
        let value = until_nul(self.lookup_value(name)?);
        Some(String::from_utf8_lossy(value).into_owned())
    }
}

pub(crate) struct SavedValues(Vec<Value>);
