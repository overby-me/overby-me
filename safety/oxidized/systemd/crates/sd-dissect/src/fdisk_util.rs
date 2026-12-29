//! `src/shared/fdisk-util.c`: what is missing in libfdisk.

use std::os::fd::{AsRawFd, BorrowedFd};

use nix::fcntl::{OFlag, openat};
use nix::sys::stat::Mode;
use sd_basic::Result;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::gpt::{
    SD_GPT_FLAG_LEGACY_BIOS_BOOTABLE, SD_GPT_FLAG_NO_BLOCK_IO_PROTOCOL,
    SD_GPT_FLAG_REQUIRED_PARTITION,
};
use sd_basic::parse_util::safe_atou;
use sd_fdisk::{FdiskContext, FdiskPartition};

use crate::dissect_image::probe_sector_size_prefer_ioctl;

/// Without a path `dir_fd` is the device. A sector size of `None` is probed, one of 0 is that of the device.
pub fn fdisk_new_context_at(
    dir_fd: BorrowedFd,
    path: Option<&str>,
    read_only: bool,
    sector_size: Option<u32>,
) -> Result<FdiskContext> {
    let opened = match path.filter(|p| !p.is_empty()) {
        Some(path) => {
            let access = if read_only {
                OFlag::O_RDONLY
            } else {
                OFlag::O_RDWR
            };
            let flags = access | OFlag::O_CLOEXEC;
            Some(openat(dir_fd, path, flags, Mode::empty())?)
        }
        None => None,
    };
    let fd = opened.as_ref().map_or(dir_fd, std::os::fd::AsFd::as_fd);
    let sector_size = match sector_size {
        Some(size) => size,
        None => probe_sector_size_prefer_ioctl(fd)?.0,
    };
    let path = format!("/proc/self/fd/{}", fd.as_raw_fd());
    FdiskContext::open(&path, read_only, sector_size)
}

/// `fdisk_partition_get_attrs_as_uint64()`. libfdisk puts spaces between the attributes with a name and those with a number, while this
/// only knows commas. So a partition that has more than one kind of them loses some here, in upstream's programs too.
pub fn fdisk_partition_get_attrs(p: &FdiskPartition) -> Result<u64> {
    p.attrs.as_deref().map_or(Ok(0), attrs_from_string)
}

/// `fdisk_partition_set_attrs_as_uint64()`. libfdisk takes numbers only for bits from 48 on. With a lower one in the mask a new
/// partition silently gets no flags at all, in upstream's programs too.
pub fn fdisk_partition_set_attrs(p: &mut FdiskPartition, flags: u64) {
    p.attrs = Some(attrs_to_string(flags));
}

fn attrs_from_string(attrs: &str) -> Result<u64> {
    let mut flags = 0;
    let mut a = Some(attrs);
    while let Some(word) =
        extract_first_word(&mut a, Some(","), ExtractFlags::DONT_COALESCE_SEPARATORS)?
    {
        flags |= match word.as_str() {
            "RequiredPartition" => SD_GPT_FLAG_REQUIRED_PARTITION,
            "NoBlockIOProtocol" => SD_GPT_FLAG_NO_BLOCK_IO_PROTOCOL,
            "LegacyBIOSBootable" => SD_GPT_FLAG_LEGACY_BIOS_BOOTABLE,
            _ => match safe_atou(word.strip_prefix("GUID:").unwrap_or(&word)) {
                Ok(u) if u < u64::BITS => 1 << u,
                Ok(_) => {
                    log_debug!("Partition flag above bit 63 ({word}), ignoring.");
                    0
                }
                Err(_) => {
                    log_debug!("Unknown partition flag '{word}', ignoring.");
                    0
                }
            },
        };
    }
    Ok(flags)
}

fn attrs_to_string(flags: u64) -> String {
    let bits: Vec<_> = (0..u64::BITS)
        .filter(|i| flags >> i & 1 != 0)
        .map(|i| i.to_string())
        .collect();
    bits.join(",")
}

#[cfg(test)]
mod tests {
    use sd_basic::id128::Id128;

    use super::*;

    #[test]
    fn attributes_survive_the_round_trip() {
        assert_eq!(attrs_to_string(0), "");
        for flags in [1, 1 << 63 | 1 << 60 | 1 << 2, u64::MAX] {
            assert_eq!(attrs_from_string(&attrs_to_string(flags)), Ok(flags));
        }
    }

    #[test]
    fn attributes_are_read_as_libfdisk_writes_them() {
        assert_eq!(
            attrs_from_string("RequiredPartition,LegacyBIOSBootable,GUID:60,63"),
            Ok(1 | 1 << 2 | 1 << 60 | 1 << 63)
        );
        assert_eq!(attrs_from_string("GUID:64,strange,1"), Ok(2));
    }

    /// On a plain file, which needs no privileges.
    #[test]
    fn a_table_is_read_back_as_written() {
        use std::os::fd::AsFd;
        let disk = Id128::make("0f0a2c5bd8be4f3d8b1d1c2a7ce8a801");
        let id = Id128::make("7a5b8e6d15b04cf7a5d3b1a0c4f4e002");
        let type_ = sd_basic::gpt::SD_GPT_LINUX_GENERIC;

        let fd = sd_basic::tmpfile_util::open_tmpfile_unlinkable(None, OFlag::O_RDWR).unwrap();
        nix::unistd::ftruncate(&fd, 16 << 20).unwrap();

        let mut c = fdisk_new_context_at(fd.as_fd(), None, false, Some(512)).unwrap();
        assert!(!c.has_label());
        c.create_gpt().unwrap();
        c.set_disk_id(disk).unwrap();
        let mut p = FdiskPartition {
            partno: Some(3),
            start: Some(2048),
            size: Some(4096),
            type_: Some(type_),
            uuid: Some(id),
            name: Some(b"a label".to_vec()),
            size_explicit: true,
            ..FdiskPartition::default()
        };
        fdisk_partition_set_attrs(&mut p, 1 << 63 | 1 << 60);
        c.add_partition(&p).unwrap();
        c.write().unwrap();
        drop(c);

        // The sector size is found through the table this time.
        let c = fdisk_new_context_at(fd.as_fd(), None, true, None).unwrap();
        assert_eq!(c.sector_size(), 512);
        assert_eq!(c.disk_id(), Ok(disk));
        let [p] = c.partitions().unwrap().try_into().unwrap();
        // The path of the context is the one in /proc of a descriptor that is long closed.
        let device = c.partition_device(&p).unwrap();
        assert!(
            device.starts_with("/proc/self/fd/") && device.ends_with("p4"),
            "{device}"
        );
        assert_eq!(
            (p.start, p.size, p.partno),
            (Some(2048), Some(4096), Some(3))
        );
        assert_eq!(p.label().as_deref(), Some("a label"));
        assert_eq!((p.uuid, p.type_), (Some(id), Some(type_)));
        assert_eq!(fdisk_partition_get_attrs(&p), Ok(1 << 63 | 1 << 60));
    }
}
