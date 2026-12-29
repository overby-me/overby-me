//! What is on a disk or in a disk image: file systems, RAID and LVM members, encrypted volumes, swap, and partition tables.
//!
//! This is libblkid's part for that, translated from util-linux 2.42.4 (LGPL-2.1-or-later), one module for each of its C files:
//! all superblocks and partition tables that it knows, with its checks, their order, and its names and values. The topology of a
//! device comes from sysfs or ioctls, which every kernel has that systemd runs on, and not from the programs of LVM, device-mapper
//! and EVMS that libblkid asks on older ones. Not here is what works with names of devices: the cache in `/run/blkid`, the search
//! for a tag, `blkid.conf`.
//!
//! What is read is from people whom nobody trusts. A length or an offset from the disk is checked before it is used, one read is
//! at most 8 MiB, and whatever follows links ends.

mod bytes;
mod checksum;
mod device;
mod encode;
mod partitions;
mod probe;
mod superblocks;
mod topology;

pub use encode::{encode_string, safe_string};
pub use partitions::{Partition, PartitionFlags, PartitionList, PartitionTable};
pub use probe::{Filter, Hints, Probe};
pub use superblocks::{SuperblockFlags, Usage, is_known_filesystem};
pub use topology::Topology;

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;
