//! What the kernel says about a device: ioctls, and `/sys/dev/block`.

use std::fs;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::ioctl::{NumberRequest, PointerRequest, ioctl_ptr};
use sd_basic::{Errno, Result};

// SAFETY: an integer.
pub(crate) const BLKSSZGET: PointerRequest<i32> = unsafe { PointerRequest::new(0x1268) };
// SAFETY: no more than that: an integer, or a size_t.
pub(crate) const BLKIOMIN: PointerRequest<[i32; 2]> = unsafe { PointerRequest::new(0x1278) };
// SAFETY: as above.
pub(crate) const BLKIOOPT: PointerRequest<[i32; 2]> = unsafe { PointerRequest::new(0x1279) };
// SAFETY: as above.
pub(crate) const BLKALIGNOFF: PointerRequest<[i32; 2]> = unsafe { PointerRequest::new(0x127a) };
// SAFETY: as above.
pub(crate) const BLKPBSZGET: PointerRequest<[i32; 2]> = unsafe { PointerRequest::new(0x127b) };
// SAFETY: as above.
pub(crate) const BLKBSZGET: PointerRequest<[i32; 2]> = unsafe { PointerRequest::new(0x8008_1270) };
// SAFETY: a number of 64 bits.
pub(crate) const BLKGETSIZE64: PointerRequest<u64> = unsafe { PointerRequest::new(0x8008_1272) };
// SAFETY: a number of 32 bits.
pub(crate) const BLKGETZONESZ: PointerRequest<u32> = unsafe { PointerRequest::new(0x8004_1284) };
const BLKREPORTZONE: libc::Ioctl = 0xc010_1282;
// SAFETY: `struct blk_zone_range`: start and length.
const BLKRESETZONE: PointerRequest<[u64; 2]> = unsafe { PointerRequest::new(0x4010_1283) };
// SAFETY: `struct floppy_fdc_state` is not larger.
const FDGETFDCSTAT: PointerRequest<[u64; 5]> = unsafe { PointerRequest::new(0x8028_0215) };
// SAFETY: `struct cdrom_multisession`.
pub(crate) const CDROMMULTISESSION: PointerRequest<[u8; 8]> =
    unsafe { PointerRequest::new(0x5310) };
// SAFETY: it takes a number.
pub(crate) const CDROM_DRIVE_STATUS: NumberRequest = unsafe { NumberRequest::new(0x5326) };
// SAFETY: it takes nothing.
pub(crate) const CDROM_GET_CAPABILITY: NumberRequest = unsafe { NumberRequest::new(0x5331) };
// SAFETY: a number of this type.
pub(crate) const CDROM_LAST_WRITTEN: PointerRequest<libc::c_long> =
    unsafe { PointerRequest::new(0x5395) };
// SAFETY: `struct opal_status`.
const IOC_OPAL_GET_STATUS: PointerRequest<[u32; 2]> = unsafe { PointerRequest::new(0x8008_70ec) };

/// A drive of this kind does not work well while it is open with `O_NONBLOCK`.
pub(crate) fn is_floppy(fd: BorrowedFd<'_>) -> bool {
    // `struct floppy_fdc_state`
    ioctl_ptr(fd, FDGETFDCSTAT, &mut [0u64; 5]).is_ok()
}

/// Locked by the drive itself, so that reading fails.
pub(crate) fn is_opal_locked(fd: BorrowedFd<'_>) -> bool {
    const OPAL_FL_LOCKED: u32 = 8;
    let mut status = [0u32; 2];
    ioctl_ptr(fd, IOC_OPAL_GET_STATUS, &mut status).is_ok() && status[0] & OPAL_FL_LOCKED != 0
}

#[repr(C)]
struct ZoneReport<const N: usize> {
    sector: u64,
    nr_zones: u32,
    flags: u32,
    /// `struct blk_zone`: start, length, write pointer, and as single bytes type, condition and more
    zones: [[u64; 8]; N],
}

pub(crate) struct Zone {
    pub conventional: bool,
    pub empty: bool,
    pub full: bool,
    pub start: u64,
    pub len: u64,
    pub write_pointer: u64,
}

/// The zones from the one on that starts at this sector of 512 bytes. All numbers are such sectors.
pub(crate) fn zones<const N: usize>(fd: BorrowedFd<'_>, sector: u64) -> Result<[Zone; N]> {
    let count = N as u32;
    let mut report = ZoneReport {
        sector,
        nr_zones: count,
        flags: 0,
        zones: [[0; 8]; N],
    };
    // SAFETY: the structure, which says for how many zones there is room.
    let request = unsafe { PointerRequest::<ZoneReport<N>>::new(BLKREPORTZONE) };
    ioctl_ptr(fd, request, &mut report)?;
    if report.nr_zones != count {
        return Err(Errno::EIO);
    }
    Ok(report.zones.map(|zone| {
        let [kind, condition, ..] = zone[3].to_ne_bytes();
        Zone {
            conventional: kind == 1,
            empty: condition == 1,
            full: condition == 0xe,
            start: zone[0],
            len: zone[1],
            write_pointer: zone[2],
        }
    }))
}

/// In sectors of 512 bytes, and all of the zone.
pub(crate) fn reset_zone(fd: BorrowedFd<'_>, sector: u64, sectors: u64) -> Result {
    ioctl_ptr(fd, BLKRESETZONE, &mut [sector, sectors]).map(drop)
}

/// `/sys/dev/block/MAJOR:MINOR`
pub(crate) struct SysfsBlock {
    dir: PathBuf,
}

impl SysfsBlock {
    pub fn new(devno: libc::dev_t) -> Option<Self> {
        let dir = PathBuf::from(format!(
            "/sys/dev/block/{}:{}",
            libc::major(devno),
            libc::minor(devno)
        ));
        dir.exists().then_some(Self { dir })
    }

    pub fn has(&self, attribute: &str) -> bool {
        self.dir.join(attribute).exists()
    }

    pub fn read<T: FromStr>(&self, attribute: &str) -> Option<T> {
        self.read_string(attribute)?.parse().ok()
    }

    fn read_string(&self, attribute: &str) -> Option<String> {
        let s = fs::read_to_string(self.dir.join(attribute)).ok()?;
        Some(s.trim_end_matches('\n').to_owned())
    }

    /// What follows "part" in the UUID of a partition that device-mapper maps for kpartx.
    fn dm_partition(&self) -> Option<String> {
        let uuid = self.read_string("dm/uuid")?;
        let prefix = uuid.split('-').next()?;
        let part = prefix.get(..4)?;
        part.eq_ignore_ascii_case("part")
            .then(|| prefix[4..].to_owned())
    }

    pub fn dm_partition_number(&self) -> Option<i32> {
        self.dm_partition()?.parse().ok()
    }

    /// The components of the path to the device, from the last one on.
    fn link(&self) -> Option<Vec<String>> {
        let link = fs::read_link(&self.dir).ok()?;
        let name = |c: std::path::Component| c.as_os_str().to_string_lossy().replace('!', "/");
        Some(link.components().rev().map(name).collect())
    }
}

/// The name of a character device in sysfs.
pub(crate) fn chrdev_name(devno: libc::dev_t) -> Option<String> {
    let link = format!(
        "/sys/dev/char/{}:{}",
        libc::major(devno),
        libc::minor(devno)
    );
    let link = fs::read_link(link).ok()?;
    Some(link.file_name()?.to_string_lossy().into_owned())
}

fn devname_to_devno(name: &str) -> Option<libc::dev_t> {
    let name = name.replace('/', "!");
    ["dev", "device/dev"].iter().find_map(|attribute| {
        let s = fs::read_to_string(format!("/sys/block/{name}/{attribute}")).ok()?;
        let (major, minor) = s.trim_end().split_once(':')?;
        Some(libc::makedev(major.parse().ok()?, minor.parse().ok()?))
    })
}

/// The disk that a partition is on, or the device itself if it is none.
pub(crate) fn devno_to_wholedisk(devno: libc::dev_t) -> Option<libc::dev_t> {
    let sys = SysfsBlock::new(devno)?;
    if sys.has("partition") {
        return devname_to_devno(sys.link()?.get(1)?);
    }
    if sys.dm_partition().is_some() {
        let mut slaves = fs::read_dir(sys.dir.join("slaves")).ok()?;
        if let (Some(Ok(slave)), None) = (slaves.next(), slaves.next())
            && let Some(disk) = devname_to_devno(&slave.file_name().to_string_lossy())
        {
            return Some(disk);
        }
    }
    Some(devno)
}

/// How the UUID of a device-mapper device starts tells what it is for.
pub(crate) struct DmUse {
    pub is_dm: bool,
    /// A part of a volume of LVM, which nobody but LVM should open.
    pub hidden: bool,
    /// Hidden, or a part of a Stratis pool
    pub private: bool,
}

pub(crate) fn dm_use(devno: libc::dev_t) -> DmUse {
    let uuid = SysfsBlock::new(devno)
        .and_then(|sys| sys.read_string("dm/uuid"))
        .filter(|uuid| !uuid.is_empty());
    let hidden = uuid
        .as_deref()
        .and_then(|uuid| uuid.strip_prefix("LVM-")?.rsplit_once('-'))
        .is_some_and(|(_, name)| !name.is_empty());
    let stratis = uuid
        .as_deref()
        .is_some_and(|uuid| uuid.starts_with("stratis-1-private"));
    DmUse {
        is_dm: uuid.is_some(),
        hidden,
        private: hidden || stratis,
    }
}

fn is_node_of(path: &Path, devno: libc::dev_t) -> bool {
    fs::metadata(path).is_ok_and(|m| m.file_type().is_block_device() && m.rdev() == devno)
}

/// Looks through `/dev` for a node, level by level, unless there is one with the name that the kernel uses.
pub(crate) fn devno_to_path(devno: libc::dev_t) -> Option<PathBuf> {
    if let Some(name) = SysfsBlock::new(devno).and_then(|s| s.link()?.into_iter().next()) {
        let path = Path::new("/dev").join(name);
        if is_node_of(&path, devno) {
            return Some(path);
        }
    }
    let mut level = vec![PathBuf::from("/dev")];
    while !level.is_empty() {
        let mut next = Vec::new();
        for dir in &level {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    let name = entry.file_name();
                    if !name.as_encoded_bytes().starts_with(b".") && name != "shm" {
                        next.push(entry.path());
                    }
                } else if (kind.is_block_device() || kind.is_symlink())
                    && is_node_of(&entry.path(), devno)
                {
                    return Some(entry.path());
                }
            }
        }
        level = next;
    }
    None
}

pub(crate) fn open_device(path: &Path) -> Result<OwnedFd> {
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    open(path, flags, Mode::empty())
}
