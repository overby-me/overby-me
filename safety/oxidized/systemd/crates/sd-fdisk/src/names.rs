//! `utils.c`: the names of partitions.

use std::path::Path;

/// `ul_canonicalize_dm_name()`
fn dm_name(node: &str) -> Option<String> {
    let name = std::fs::read_to_string(format!("/sys/block/{node}/dm/name")).ok()?;
    let name = name.lines().next().filter(|name| !name.is_empty())?;
    let path = format!("/dev/mapper/{name}");
    Path::new(&path).exists().then_some(path)
}

/// The device node of a partition, whose number counts from 1. It need not exist.
pub fn fdisk_partname(dev: &str, partno: usize) -> String {
    if dev.is_empty() {
        return partno.to_string();
    }
    // Nobody can guess what the partitions of /dev/dm-N are called.
    let mapped = dev
        .strip_prefix("/dev/dm-")
        .and_then(|_| dm_name(&dev[5..]));
    let dev = mapped.as_deref().unwrap_or(dev);

    let (dev, separator) = match dev.strip_suffix("disc") {
        // Those of devfs
        Some(directory) => (directory, "part"),
        None if dev.ends_with(|c: char| c.is_ascii_digit()) => (dev, "p"),
        None => (dev, ""),
    };
    let is_link = ["/dev/disk/by-id", "/dev/disk/by-path", "/dev/mapper"]
        .iter()
        .any(|directory| dev.starts_with(directory));
    if !is_link {
        return format!("{dev}{separator}{partno}");
    }
    // udev and kpartx append "-partN", others a number, or a letter and a number.
    ["", "p"]
        .iter()
        .map(|separator| format!("{dev}{separator}{partno}"))
        .find(|name| Path::new(name).exists())
        .unwrap_or_else(|| format!("{dev}-part{partno}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partitions_are_named_like_the_kernel_and_udev_do_it() {
        for (dev, name) in [
            ("/dev/sda", "/dev/sda4"),
            ("/dev/nvme0n1", "/dev/nvme0n1p4"),
            (
                "/dev/disk/by-id/no-such-disk",
                "/dev/disk/by-id/no-such-disk-part4",
            ),
            (
                "/dev/disk/by-path/no-such-0",
                "/dev/disk/by-path/no-such-0-part4",
            ),
            ("/dev/discs/disc0/disc", "/dev/discs/disc0/part4"),
            ("/dev/dm-no", "/dev/dm-no4"),
            ("image", "image4"),
            ("", "4"),
        ] {
            assert_eq!(fdisk_partname(dev, 4), name);
        }
    }
}
