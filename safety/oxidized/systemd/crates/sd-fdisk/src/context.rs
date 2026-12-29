//! `context.c` and `label.c`: a device, and the table on it.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, SFlag, fstat};
use nix::sys::uio::{pread, pwrite};
use nix::unistd::fsync;
use sd_basic::id128::Id128;
use sd_basic::{Errno, Result};
use sd_blkid::{PartitionFlags, Probe, SuperblockFlags};

use crate::alignment::Metrics;
use crate::gpt::{Device, Gpt, MbrKind, has_mbr_signature, mbr_kind, protect_mbr, usable_area};
use crate::names::fdisk_partname;
use crate::partition::FdiskPartition;

nix::ioctl_read_bad!(blksszget, libc::BLKSSZGET, libc::c_int);
nix::ioctl_read!(blkgetsize64, 0x12, 114, libc::size_t);

enum Label {
    Gpt(Gpt),
    /// Of DOS, BSD, SGI or Sun
    Other,
}

/// Changes stay in memory until [`write`](Self::write).
pub struct FdiskContext {
    disk: Disk,
    /// As the messages and the names of partitions have it
    name: String,
    is_read_only: bool,
    /// One that the device does not have, or 0
    user_sector_size: u64,
    metrics: Metrics,
    first_sector: Vec<u8>,
    label: Option<Label>,
}

struct Disk {
    fd: OwnedFd,
    /// Of a plain file, when it was opened: writing the table can make it larger.
    file_size: Option<u64>,
}

impl Device for Disk {
    fn read(&self, offset: u64, mut buffer: &mut [u8]) -> Result {
        let mut offset = i64::try_from(offset).ok().ok_or(Errno::EINVAL)?;
        while !buffer.is_empty() {
            match pread(&self.fd, buffer, offset) {
                // Too small
                Ok(0) => return Err(Errno::EINVAL),
                Ok(n) => {
                    buffer = &mut buffer[n..];
                    offset = offset.checked_add(n as i64).ok_or(Errno::EINVAL)?;
                }
                Err(Errno::EINTR) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

impl Disk {
    fn new(fd: OwnedFd) -> Result<Self> {
        let st = fstat(&fd)?;
        let file_size = match SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT {
            SFlag::S_IFREG => Some(u64::try_from(st.st_size).unwrap_or(0)),
            SFlag::S_IFBLK => None,
            _ => return Err(Errno::EINVAL),
        };
        Ok(Self { fd, file_size })
    }

    /// All of the data, and waits until it is there.
    fn write(&self, offset: u64, mut data: &[u8]) -> Result {
        let mut offset = i64::try_from(offset).ok().ok_or(Errno::EINVAL)?;
        while !data.is_empty() {
            match pwrite(&self.fd, data, offset) {
                Ok(0) => return Err(Errno::ENOSPC),
                Ok(n) => {
                    data = &data[n..];
                    offset = offset.checked_add(n as i64).ok_or(Errno::EINVAL)?;
                }
                Err(Errno::EINTR) => {}
                Err(e) => return Err(e),
            }
        }
        fsync(&self.fd)
    }

    /// Asks the device about itself.
    fn metrics(&self, user_sector_size: u64) -> Result<Metrics> {
        let (sector_size, size) = if let Some(size) = self.file_size {
            (512, size)
        } else {
            let fd = self.fd.as_raw_fd();
            let (mut sector_size, mut size) = (0, 0);
            // SAFETY: the kernel writes one integer of the type that the request is about.
            unsafe { blksszget(fd, &raw mut sector_size) }?;
            // SAFETY: as above.
            unsafe { blkgetsize64(fd, &raw mut size) }?;
            (u64::try_from(sector_size).unwrap_or(0), size as u64)
        };
        let is_possible = |size: u64| size.is_power_of_two() && (512..=1 << 16).contains(&size);
        if !is_possible(sector_size) || user_sector_size != 0 && !is_possible(user_sector_size) {
            return Err(Errno::EINVAL);
        }
        let topology = Probe::new(self.fd.as_fd(), 0, 0)
            .ok()
            .and_then(|mut pr| pr.topology());
        let m = Metrics::new(
            topology.unwrap_or_default(),
            sector_size,
            size,
            user_sector_size,
        );
        if m.total_sectors == 0 {
            return Err(Errno::EINVAL);
        }
        Ok(m)
    }

    /// What `fdisk_check_collisions()` does: libfdisk refuses a device on which nobody can look for file systems.
    fn check_readable(&self, sector_size: u64) -> Result {
        let mut pr = Probe::new(self.fd.as_fd(), 0, 0)?;
        pr.set_sector_size(sector_size as u32);
        pr.enable_superblocks(true);
        pr.set_superblock_flags(
            SuperblockFlags::TYPE | SuperblockFlags::MAGIC | SuperblockFlags::BADCSUM,
        );
        pr.enable_partitions(true);
        pr.set_partition_flags(PartitionFlags::FORCE_GPT | PartitionFlags::MAGIC);
        pr.do_probe().map(drop)
    }

    /// Of the kinds that have their magic number in the first sector, and BSD.
    fn has_other_label(&self, sector: &[u8]) -> bool {
        const AIX: &[u8] = b"\xc9\xc2\xd4\xc1";
        const SGI: &[u8] = b"\x0b\xe5\xa9\x41";
        const SUN: &[u8] = b"\xda\xbe";
        const BSD: u32 = 0x8256_4557;
        const BSD_AT: usize = if cfg!(any(target_arch = "powerpc", target_arch = "powerpc64")) {
            64
        } else {
            512
        };
        let is_dos = has_mbr_signature(sector) && !sector.starts_with(AIX);
        let mut start = [0; 1024];
        let is_bsd = self.read(0, &mut start).is_ok()
            && [BSD_AT, BSD_AT + 132]
                .iter()
                .all(|at| start[*at..].starts_with(&BSD.to_ne_bytes()));
        is_dos || is_bsd || sector.starts_with(SGI) || sector[508..510] == *SUN
    }
}

impl FdiskContext {
    /// `fdisk_assign_device()`. A sector size of 0 is that of the device. While the context exists, nobody else can mount a block
    /// device, except if it is in use already.
    pub fn open(path: &str, is_read_only: bool, sector_size: u32) -> Result<Self> {
        let open = |flags| open(path, flags | OFlag::O_CLOEXEC, Mode::empty());
        let fd = if is_read_only {
            open(OFlag::O_RDONLY)?
        } else {
            match open(OFlag::O_RDWR | OFlag::O_EXCL) {
                Err(Errno::EBUSY) => open(OFlag::O_RDWR)?,
                fd => fd?,
            }
        };
        Self::new(fd, path, is_read_only, sector_size)
    }

    /// `fdisk_assign_device_by_fd()`. The name is that of the device.
    pub fn from_fd(
        fd: BorrowedFd<'_>,
        name: &str,
        is_read_only: bool,
        sector_size: u32,
    ) -> Result<Self> {
        Self::new(
            sd_basic::fd_util::fd_dup(fd)?,
            name,
            is_read_only,
            sector_size,
        )
    }

    fn new(fd: OwnedFd, name: &str, is_read_only: bool, sector_size: u32) -> Result<Self> {
        let disk = Disk::new(fd)?;
        let user_sector_size = sector_size.into();
        let metrics = disk.metrics(user_sector_size)?;
        let mut first_sector = vec![0; metrics.sector_size as usize];
        disk.read(0, &mut first_sector)?;
        disk.check_readable(metrics.sector_size)?;

        let gpt = match mbr_kind(&first_sector) {
            MbrKind::None => None,
            _ => Gpt::read(&disk, &metrics, is_read_only),
        };
        let label = match gpt {
            Some(gpt) => Some(Label::Gpt(gpt)),
            None => disk.has_other_label(&first_sector).then_some(Label::Other),
        };
        let mut c = Self {
            disk,
            name: name.to_owned(),
            is_read_only,
            user_sector_size,
            metrics,
            first_sector,
            label,
        };
        if let Some(Label::Gpt(gpt)) = &c.label {
            (c.metrics.first_lba, c.metrics.last_lba) = (gpt.first_usable(), gpt.last_usable());
        }
        Ok(c)
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.disk.fd.as_fd()
    }

    /// Whether there is a partition table, of whatever kind.
    pub fn has_label(&self) -> bool {
        self.label.is_some()
    }

    pub fn is_gpt(&self) -> bool {
        matches!(self.label, Some(Label::Gpt(_)))
    }

    /// In bytes
    pub fn sector_size(&self) -> u64 {
        self.metrics.sector_size
    }

    /// What partitions are aligned to, in bytes
    pub fn grain_size(&self) -> u64 {
        self.metrics.grain
    }

    /// The first sector for partitions
    pub fn first_lba(&self) -> u64 {
        self.metrics.first_lba
    }

    /// The last sector for partitions
    pub fn last_lba(&self) -> u64 {
        self.metrics.last_lba
    }

    pub fn sectors(&self) -> u64 {
        self.metrics.total_sectors
    }

    fn gpt(&self) -> Result<&Gpt> {
        match &self.label {
            Some(Label::Gpt(gpt)) => Ok(gpt),
            _ => Err(Errno::EINVAL),
        }
    }

    fn gpt_mut(&mut self) -> Result<(&mut Gpt, &Metrics)> {
        match &mut self.label {
            Some(Label::Gpt(gpt)) => Ok((gpt, &self.metrics)),
            _ => Err(Errno::EINVAL),
        }
    }

    /// An empty table with a random UUID, instead of what there is.
    pub fn create_gpt(&mut self) -> Result {
        self.label = None;
        let mut m = self.disk.metrics(self.user_sector_size)?;
        let (first, last, _) = usable_area(&m)?;
        m.first_lba = m.first_lba.max(first);
        m.last_lba = m.last_lba.min(last);
        self.first_sector = vec![0; m.sector_size as usize];
        protect_mbr(&mut self.first_sector, &m);
        self.label = Some(Label::Gpt(Gpt::new(&m)?));
        self.metrics = m;
        Ok(())
    }

    /// `fdisk_write_disklabel()`. After an error the disk has at least one valid copy of the table, the old or the new one.
    pub fn write(&mut self) -> Result {
        if self.is_read_only {
            return Err(Errno::EINVAL);
        }
        let gpt = match &mut self.label {
            Some(Label::Gpt(gpt)) => gpt,
            // It cannot have been changed.
            Some(Label::Other) => return Ok(()),
            None => return Err(Errno::EINVAL),
        };
        for (offset, data) in gpt.writes(&self.metrics)? {
            self.disk.write(offset, data)?;
        }
        gpt.written();
        if mbr_kind(&self.first_sector) == MbrKind::Hybrid {
            return Ok(());
        }
        protect_mbr(&mut self.first_sector, &self.metrics);
        let mut current = [0; 512];
        let is_there = self.disk.read(0, &mut current).is_ok();
        if is_there && self.first_sector.starts_with(&current) {
            return Ok(());
        }
        self.disk.write(0, &self.first_sector)
    }

    /// How many the table has room for
    pub fn max_partitions(&self) -> usize {
        self.gpt().map_or(0, Gpt::len)
    }

    /// An error if there is none with this number.
    pub fn partition(&self, partno: usize) -> Result<FdiskPartition> {
        self.gpt()?.partition(partno).ok_or(Errno::EINVAL)
    }

    /// By their numbers
    pub fn partitions(&self) -> Result<Vec<FdiskPartition>> {
        let gpt = self.gpt()?;
        Ok((0..gpt.len()).filter_map(|i| gpt.partition(i)).collect())
    }

    /// `fdisk_set_partition()`: adds it if it is not there. After an error some of the changes may have been made.
    pub fn set_partition(&mut self, partno: usize, pa: &FdiskPartition) -> Result {
        let (gpt, m) = self.gpt_mut()?;
        let mut pa = pa.clone();
        if !gpt.is_taken(partno) {
            pa.partno = Some(partno);
            return gpt.add(m, &pa).map(drop);
        }
        if pa.start.is_some() || pa.size.is_some() {
            let (start, size) = gpt.check_resize(m, partno, pa.start, pa.size)?;
            (pa.start, pa.size) = (Some(start), size);
        }
        gpt.set(partno, &pa)
    }

    /// Returns the number that it got. It needs a start and a size. Whether it overlaps the next one is only checked when the table is
    /// written.
    pub fn add_partition(&mut self, pa: &FdiskPartition) -> Result<usize> {
        let (gpt, m) = self.gpt_mut()?;
        gpt.add(m, pa)
    }

    pub fn delete_partition(&mut self, partno: usize) -> Result {
        self.gpt_mut()?.0.delete(partno)
    }

    pub fn disk_id(&self) -> Result<Id128> {
        self.gpt().map(Gpt::disk_id)
    }

    pub fn set_disk_id(&mut self, id: Id128) -> Result {
        self.gpt_mut()?.0.set_disk_id(id);
        Ok(())
    }

    /// The device node of the partition, which does not exist if this is about a plain file.
    pub fn partition_device(&self, pa: &FdiskPartition) -> Option<String> {
        Some(fdisk_partname(&self.name, pa.partno?.checked_add(1)?))
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::os::unix::fs::FileExt;

    use sd_basic::memfd_util::memfd_new;

    use super::*;

    fn disk(size: u64) -> File {
        let file = File::from(memfd_new(None).unwrap());
        file.set_len(size).unwrap();
        file
    }

    #[test]
    fn a_table_is_read_back_as_it_was_written() {
        for sector_size in [512, 1024, 2048, 4096] {
            let file = disk(16 << 20);
            let open = |is_read_only| {
                FdiskContext::from_fd(file.as_fd(), "/dev/sda", is_read_only, sector_size).unwrap()
            };
            let id = Id128::make("0f0a2c5bd8be4f3d8b1d1c2a7ce8a801");
            let pa = FdiskPartition {
                partno: Some(3),
                start: Some(2048),
                size: Some(100),
                type_: Some(Id128::make("4d21b016b53445c2a9fb5c16e091fd2d")),
                uuid: Some(Id128::make("7a5b8e6d15b04cf7a5d3b1a0c4f4e002")),
                name: Some(b"a label".to_vec()),
                attrs: Some("GUID:60,63".into()),
                size_explicit: true,
                partno_follow_default: false,
            };

            let mut c = open(false);
            assert!(!c.has_label());
            c.create_gpt().unwrap();
            c.set_disk_id(id).unwrap();
            assert_eq!(c.add_partition(&pa), Ok(3));
            c.write().unwrap();

            let mut c = open(true);
            assert!(c.is_gpt());
            assert_eq!(c.disk_id(), Ok(id));
            assert_eq!(c.partitions(), Ok(vec![pa.clone()]));
            assert_eq!(c.partition_device(&pa).as_deref(), Some("/dev/sda4"));
            assert_eq!(c.write(), Err(Errno::EINVAL));
        }
    }

    #[test]
    fn the_backup_follows_the_end_of_the_disk() {
        let file = disk(1 << 20);
        let open = || FdiskContext::from_fd(file.as_fd(), "", false, 512).unwrap();
        let mut c = open();
        c.create_gpt().unwrap();
        c.write().unwrap();
        assert_eq!(c.last_lba(), 2048 - 34);

        file.set_len(2 << 20).unwrap();
        let mut c = open();
        assert_eq!(c.last_lba(), 4096 - 34);
        c.write().unwrap();
        let mut signature = [0; 8];
        file.read_exact_at(&mut signature, (2 << 20) - 512).unwrap();
        assert_eq!(&signature, b"EFI PART");
    }

    #[test]
    fn nothing_else_is_taken_for_a_disk() {
        let open = |file: &File, sector_size| {
            FdiskContext::from_fd(file.as_fd(), "", false, sector_size).err()
        };
        assert_eq!(open(&disk(0), 512), Some(Errno::EINVAL));
        assert_eq!(open(&disk(4095), 4096), Some(Errno::EINVAL));
        assert_eq!(open(&disk(1 << 20), 513), Some(Errno::EINVAL));
        assert_eq!(open(&disk(1 << 20), 256), Some(Errno::EINVAL));
        let null = File::open("/dev/null").unwrap();
        assert_eq!(open(&null, 512), Some(Errno::EINVAL));
    }

    #[test]
    fn other_tables_are_noticed_and_replaced() {
        for (at, magic) in [
            (510, &b"\x55\xaa"[..]),
            (508, b"\xda\xbe"),
            (0, b"\x0b\xe5\xa9\x41"),
        ] {
            let file = disk(1 << 20);
            file.write_all_at(magic, at).unwrap();
            let mut c = FdiskContext::from_fd(file.as_fd(), "", false, 512).unwrap();
            assert!(c.has_label() && !c.is_gpt());
            assert!(c.partitions().is_err());
            c.create_gpt().unwrap();
            c.write().unwrap();
            let c = FdiskContext::from_fd(file.as_fd(), "", true, 512).unwrap();
            assert!(c.is_gpt());
        }
    }
}
