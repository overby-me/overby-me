//! `src/shared/blockdev-list.c`

use bitflags::bitflags;
use sd_basic::ansi_color::{ansi_grey, ansi_normal, on_tty};
use sd_basic::blockdev_util::block_get_whole_disk;
use sd_basic::errno::errno_is_device_absent;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::path_util::path_startswith;
use sd_basic::{Errno, Result, log_debug_errno};
use sd_device::{
    Device, DeviceEnumerator, log_device_debug, log_device_debug_errno, log_device_full_errno,
    log_device_warning, log_device_warning_errno,
};

use crate::blockdev_util::{blockdev_get_root, blockdev_partscan_enabled};

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct BlockDevListFlags: u32 {
        const SHOW_SYMLINKS = 1 << 0;
        const REQUIRE_PARTITION_SCANNING = 1 << 1;
        const IGNORE_VIRTUAL = 1 << 2;
        const IGNORE_PARTITIONS = 1 << 3;
        /// Those of the modules brd and zram
        const IGNORE_RAMDISK = 1 << 4;
        /// The one that we are booted from
        const IGNORE_ROOT = 1 << 5;
        /// Usually drives without a medium
        const IGNORE_EMPTY = 1 << 6;
        const IGNORE_READ_ONLY = 1 << 7;
        const REQUIRE_LUKS = 1 << 8;
        /// Fill in `model`, `vendor`, `subsystem` and `read_only`
        const METADATA = 1 << 9;
        /// Fill in `diskseq`
        const DISKSEQ = 1 << 10;
        /// Fill in `read_bytes` and `write_bytes`
        const RW_STATS = 1 << 11;

        /// What the kernel can change about a device that is there
        const DYNAMIC_FILTERS_MASK = Self::IGNORE_EMPTY.bits() | Self::IGNORE_READ_ONLY.bits();
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockDevice {
    pub node: String,
    pub symlinks: Vec<String>,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub subsystem: Option<String>,
    pub diskseq: Option<u64>,
    /// In bytes
    pub size: Option<u64>,
    pub read_bytes: Option<u64>,
    pub write_bytes: Option<u64>,
    pub read_only: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockDevListMatch {
    /// Never of interest
    No,
    Yes(BlockDevice),
    /// Only one of the filters whose result can change speaks against it.
    Filtered(BlockDevice),
    /// There was an error, which has been logged.
    Skipped,
}

fn blockdev_get_prop(d: &Device, props: &[&str]) -> Option<String> {
    for prop in props {
        match d.property_value(prop) {
            Ok(m) if !m.is_empty() => return Some(m),
            Ok(_) | Err(Errno::ENOENT) => {}
            Err(e) => {
                log_device_debug_errno!(d, e, "Failed to acquire '{prop}' from device, ignoring");
            }
        }
    }
    None
}

/// What the device is attached with, for example "nvme".
fn blockdev_get_subsystem(d: &Device) -> Option<String> {
    if let Some(s) = blockdev_get_prop(d, &["ID_BLOCK_SUBSYSTEM"]) {
        return Some(s);
    }
    let mut q = d.clone();
    loop {
        q = match q.parent() {
            Ok(parent) => parent,
            Err(e) => {
                if e != Errno::ENOENT {
                    log_device_debug_errno!(&q, e, "Failed to get parent device, ignoring");
                }
                return None;
            }
        };
        match q.subsystem() {
            Ok(s) if !s.is_empty() && s != "block" => return Some(s),
            Ok(_) => {}
            Err(e) => {
                log_device_debug_errno!(&q, e, "Failed to get subsystem of device, ignoring");
            }
        }
    }
}

/// The devices to leave out with `IGNORE_ROOT`: the partition and its disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RootDevnos {
    root: Option<libc::dev_t>,
    whole_root: Option<libc::dev_t>,
}

pub fn blockdev_list_get_root_devnos(flags: BlockDevListFlags) -> RootDevnos {
    let mut ret = RootDevnos::default();
    if !flags.contains(BlockDevListFlags::IGNORE_ROOT) {
        return ret;
    }
    match blockdev_get_root(LOG_DEBUG) {
        Ok(root) => ret.root = root,
        Err(e) => {
            log_debug_errno!(e, "Failed to get block device of root device, ignoring");
        }
    }
    if let Some(root) = ret.root {
        ret.whole_root = block_get_whole_disk(root)
            .map_err(|e| {
                log_debug_errno!(
                    e,
                    "Failed to get whole block device of root device, ignoring"
                )
            })
            .ok();
    }
    ret
}

/// Bytes read and written, of the line in the attribute `stat`. The kernel counts sectors of 512 bytes there.
fn parse_stat(dev: &Device, node: &str) -> Option<(u64, u64)> {
    let v = dev
        .sysattr_value("stat")
        .map_err(|e| {
            let level = if errno_is_device_absent(e) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_device_full_errno!(
                dev,
                level,
                e,
                "{node}: failed to read 'stat' attribute, ignoring"
            )
        })
        .ok()?;
    let field = |i| {
        v.split_whitespace()
            .nth(i)
            .and_then(|f: &str| f.parse::<u64>().ok())
    };
    let (Some(read), Some(written)) = (field(2), field(6)) else {
        log_device_warning!(dev, "{node}: failed to parse 'stat' attribute.");
        return None;
    };
    let bytes = read.checked_mul(512).zip(written.checked_mul(512));
    if bytes.is_none() {
        log_device_debug!(dev, "{node}: sector counters out of range, ignoring.");
    }
    bytes
}

pub fn blockdev_list_one(
    dev: &Device,
    flags: BlockDevListFlags,
    root: RootDevnos,
) -> BlockDevListMatch {
    use BlockDevListFlags as F;
    use BlockDevListMatch::{Filtered, No, Skipped, Yes};

    macro_rules! or_skip {
        ($r:expr, $($message:tt)+) => {
            match $r {
                Ok(v) => v,
                Err(e) => {
                    log_device_warning_errno!(dev, e, $($message)+);
                    return Skipped;
                }
            }
        };
    }

    let node = or_skip!(
        dev.devname(),
        "Failed to get device node of discovered block device, ignoring"
    );

    if flags.contains(F::IGNORE_ROOT) && root.root.is_some() {
        let devno = or_skip!(
            dev.devnum(),
            "Failed to get major/minor of discovered block device, ignoring"
        );
        if root.root == Some(devno) || root.whole_root == Some(devno) {
            return No;
        }
    }
    if flags.contains(F::IGNORE_VIRTUAL)
        && path_startswith(&dev.devpath(), "/devices/virtual/").is_some()
    {
        return No;
    }
    if flags.contains(F::IGNORE_PARTITIONS)
        && or_skip!(
            dev.is_devtype(Some("partition")),
            "Failed to check if device is a partition '{node}', ignoring"
        )
    {
        return No;
    }
    if flags.contains(F::IGNORE_RAMDISK)
        && or_skip!(
            dev.sysname_startswith(&["ram", "zram"]),
            "Failed to check device name of discovered block device '{node}', ignoring"
        )
        .is_some()
    {
        return No;
    }
    if flags.contains(F::REQUIRE_PARTITION_SCANNING)
        && !or_skip!(
            blockdev_partscan_enabled(dev),
            "Unable to determine whether '{node}' supports partition scanning, skipping device"
        )
    {
        log_device_debug!(
            dev,
            "Device '{node}' does not support partition scanning, skipping."
        );
        return No;
    }
    if flags.contains(F::REQUIRE_LUKS) {
        match dev.property_value("ID_FS_TYPE") {
            Ok(t) if t == "crypto_LUKS" => {}
            Ok(_) | Err(Errno::ENOENT) => return No,
            Err(e) => {
                log_device_warning_errno!(
                    dev,
                    e,
                    "Failed to acquire ID_FS_TYPE of device '{node}', ignoring"
                );
                return Skipped;
            }
        }
    }

    let mut dynamic_filtered = false;
    let size = dev
        .sysattr_u64("size")
        .map_err(|e| {
            log_device_debug_errno!(
                dev,
                e,
                "Failed to acquire size of device '{node}', ignoring"
            )
        })
        .ok()
        .and_then(|sectors| sectors.checked_mul(512));
    if size == Some(0) && flags.contains(F::IGNORE_EMPTY) {
        log_device_debug!(
            dev,
            "Device '{node}' has a zero size, assuming drive without a medium."
        );
        dynamic_filtered = true;
    }

    let mut read_only = None;
    if flags.intersects(F::IGNORE_READ_ONLY | F::METADATA) {
        read_only = dev
            .sysattr_bool("ro")
            .map_err(|e| {
                log_device_debug_errno!(
                    dev,
                    e,
                    "Failed to acquire read-only flag of device '{node}', ignoring"
                )
            })
            .ok();
        if read_only == Some(true) && flags.contains(F::IGNORE_READ_ONLY) {
            log_device_debug!(dev, "Device '{node}' is read-only.");
            dynamic_filtered = true;
        }
    }

    let mut d = BlockDevice {
        size,
        read_only,
        ..Default::default()
    };
    if flags.contains(F::SHOW_SYMLINKS) {
        d.symlinks = dev.devlinks();
        d.symlinks.sort();
    }
    if flags.contains(F::METADATA) {
        d.model = blockdev_get_prop(dev, &["ID_MODEL_FROM_DATABASE", "ID_MODEL"]);
        d.vendor = blockdev_get_prop(dev, &["ID_VENDOR_FROM_DATABASE", "ID_VENDOR"]);
        d.subsystem = blockdev_get_subsystem(dev);
    }
    if flags.contains(F::DISKSEQ) {
        d.diskseq = dev
            .diskseq()
            .map_err(|e| {
                log_device_debug_errno!(
                    dev,
                    e,
                    "Failed to acquire diskseq of device '{node}', ignoring"
                )
            })
            .ok();
    }
    if flags.contains(F::RW_STATS) {
        (d.read_bytes, d.write_bytes) = parse_stat(dev, &node).unzip();
    }
    d.node = node;
    if dynamic_filtered {
        Filtered(d)
    } else {
        Yes(d)
    }
}

fn enumerate(flags: BlockDevListFlags) -> Vec<Device> {
    use BlockDevListFlags as F;
    let mut e = DeviceEnumerator::new();
    e.add_match_subsystem("block", true);
    // Links and most properties come from udev's database.
    if !flags.intersects(F::REQUIRE_LUKS | F::SHOW_SYMLINKS | F::METADATA) {
        e.allow_uninitialized();
    }
    if flags.contains(F::REQUIRE_LUKS) {
        e.add_match_property("ID_FS_TYPE", Some("crypto_LUKS"));
    }
    e.devices()
}

pub fn blockdev_list(flags: BlockDevListFlags) -> Vec<BlockDevice> {
    let root = blockdev_list_get_root_devnos(flags);
    let matches = |dev| match blockdev_list_one(&dev, flags, root) {
        BlockDevListMatch::Yes(d) => Some(d),
        _ => None,
    };
    enumerate(flags).into_iter().filter_map(matches).collect()
}

/// `blockdev_list()` without a place for the result: prints the nodes.
pub fn blockdev_list_print(flags: BlockDevListFlags) -> Result {
    use std::io::Write;
    let mut out = sd_basic::stdio::stdout();
    for d in blockdev_list(flags) {
        let _ = writeln!(out, "{}", d.node);
        for sl in d.symlinks {
            let indent = if on_tty() { "    " } else { "" };
            let _ = writeln!(out, "{indent}{}{sl}{}", ansi_grey(), ansi_normal());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Of test-blockdev-list.c, which only prints what it finds.
    #[test]
    fn finds_only_what_was_asked_for() {
        use BlockDevListFlags as F;
        let all = blockdev_list(F::empty());
        let disks = blockdev_list(
            F::IGNORE_VIRTUAL | F::IGNORE_PARTITIONS | F::IGNORE_RAMDISK | F::RW_STATS,
        );
        for d in &disks {
            assert!(all.iter().any(|a| a.node == d.node), "{}", d.node);
            assert!(
                !d.node.starts_with("/dev/loop") && !d.node.starts_with("/dev/zram"),
                "{}",
                d.node
            );
            assert!(d.symlinks.is_empty() && d.read_only.is_none() && d.diskseq.is_none());
        }
    }
}
