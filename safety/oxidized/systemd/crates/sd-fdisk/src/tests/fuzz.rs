//! Damaged partition tables, and changes to them, see `fuzz-harness`.

use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;

use sd_basic::id128::Id128;
use sd_basic::log::fuzz_setup_logging;
use sd_basic::memfd_util::memfd_new;
use sd_basic::{Errno, Result};
use sd_blkid::Topology;

use crate::alignment::Metrics;
use crate::gpt::{Device, Gpt};
use crate::{FdiskContext, FdiskPartition};

/// An input has options, some changes to make, and pieces of a disk: the MBR, and both tables with the first eight entries.
const OPS: usize = 8 * OP;
const OP: usize = 16;
const SECTOR: usize = 512;
const ENTRIES: usize = 8 * 128;
const LENGTH: usize = 1 + OPS + 3 * SECTOR + 2 * ENTRIES;
const SECTORS: usize = 2048;

struct Image(Vec<u8>);

impl Device for Image {
    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result {
        let start = usize::try_from(offset).ok().ok_or(Errno::EINVAL)?;
        let end = start.checked_add(buffer.len()).ok_or(Errno::EINVAL)?;
        buffer.copy_from_slice(self.0.get(start..end).ok_or(Errno::EINVAL)?);
        Ok(())
    }
}

impl Image {
    const BACKUP: usize = SECTORS - 1;
    const PLACES: [(usize, usize); 5] = [
        (0, SECTOR),
        (SECTOR, SECTOR),
        (2 * SECTOR, ENTRIES),
        ((Self::BACKUP - 32) * SECTOR, ENTRIES),
        (Self::BACKUP * SECTOR, SECTOR),
    ];

    fn new(mut pieces: &[u8], has_valid_checksums: bool) -> Self {
        let mut image = vec![0; SECTORS * SECTOR];
        for (at, len) in Self::PLACES {
            let (piece, rest) = pieces.split_at(len.min(pieces.len()));
            image[at..at + piece.len()].copy_from_slice(piece);
            pieces = rest;
        }
        let mut image = Self(image);
        if has_valid_checksums {
            image.fix_checksum(1);
            image.fix_checksum(Self::BACKUP);
        }
        image
    }

    /// Random input never has them.
    fn fix_checksum(&mut self, lba: usize) {
        let at = lba * SECTOR;
        let number = |of: &[u8], i: usize| -> usize {
            u32::from_le_bytes(of[i..i + 4].try_into().unwrap()) as usize
        };
        let header = &self.0[at..at + SECTOR];
        let size = number(header, 12).min(SECTOR);
        let array = number(header, 72) * SECTOR;
        let len = number(header, 80).saturating_mul(number(header, 84));
        let array = array..array.saturating_add(len);
        if let Some(entries) = self.0.get(array) {
            let crc = crate::gpt::crc32(entries);
            self.0[at + 88..at + 92].copy_from_slice(&crc.to_le_bytes());
        }
        self.0[at + 16..at + 20].fill(0);
        let crc = crate::gpt::crc32(&self.0[at..at + size]);
        self.0[at + 16..at + 20].copy_from_slice(&crc.to_le_bytes());
    }

    fn pieces(&self) -> Vec<u8> {
        let pieces = Self::PLACES.map(|(at, len)| &self.0[at..at + len]);
        pieces.concat()
    }

    fn partitions(&self, m: &Metrics) -> Option<Vec<FdiskPartition>> {
        let gpt = Gpt::read(self, m, false)?;
        Some((0..gpt.len()).filter_map(|i| gpt.partition(i)).collect())
    }
}

/// What to do with the table, the numbers mostly small enough to make sense.
fn change(c: &mut FdiskContext, op: &[u8]) -> Result {
    let word = |i: usize| u64::from(u16::from_le_bytes([op[i], op[i + 1]]));
    let number = |i: usize| match word(i) {
        n @ 0..0xf000 => Some(n % SECTORS as u64),
        0xf000..0xf800 => None,
        n => Some(n.cast_signed().wrapping_sub(0xfc00).cast_unsigned()),
    };
    let has = |bit: u8| op[1] >> bit & 1 != 0;
    let pa = FdiskPartition {
        partno: Some(usize::from(op[2])),
        start: number(4),
        size: number(6),
        type_: has(0).then(|| Id128::from_bytes([op[8]; 16])),
        uuid: has(1).then(|| Id128::from_bytes([op[9]; 16])),
        name: has(2).then(|| op[8..].to_vec()),
        attrs: has(3).then(|| String::from_utf8_lossy(&op[10..]).into_owned()),
        size_explicit: has(4),
        partno_follow_default: has(5),
    };
    match op[0] % 5 {
        0 => c.add_partition(&pa).map(drop),
        1 => c.set_partition(op[2].into(), &pa),
        2 => c.delete_partition(op[2].into()),
        3 => c.set_disk_id(Id128::from_bytes([op[8]; 16])),
        _ => c.create_gpt(),
    }
}

#[test]
#[ignore = "takes long"]
fn fuzz_partition_table() {
    fuzz_setup_logging();
    let m = Metrics::new(Topology::default(), 512, (SECTORS * SECTOR) as u64, 0);
    let seed = |n: u64, options: u8| {
        let disk = std::fs::File::from(memfd_new(None).unwrap());
        disk.set_len((SECTORS * SECTOR) as u64).unwrap();
        let mut c = FdiskContext::from_fd(disk.as_fd(), "", false, 512).unwrap();
        c.create_gpt().unwrap();
        c.set_disk_id(Id128::from_bytes([7; 16])).unwrap();
        for i in 0..n {
            let pa = FdiskPartition {
                start: Some(100 + 200 * i),
                size: Some(100),
                uuid: Some(Id128::from_bytes([1 + i as u8; 16])),
                name: Some(format!("name {i}").into()),
                attrs: Some("48".into()),
                partno_follow_default: true,
                ..FdiskPartition::default()
            };
            c.add_partition(&pa).unwrap();
        }
        c.write().unwrap();
        let mut image = Image(vec![0; SECTORS * SECTOR]);
        disk.read_exact_at(&mut image.0, 0).unwrap();
        let mut data = vec![0; 1 + OPS];
        data[0] = options;
        for (i, op) in data[1..].as_chunks_mut::<OP>().0.iter_mut().enumerate() {
            *op = [
                i as u8,
                0x3f,
                i as u8,
                0,
                (90 * i) as u8,
                0,
                40,
                0,
                1,
                2,
                b'6',
                b'0',
                0,
                0,
                0,
                0,
            ];
        }
        data.extend(image.pieces());
        data
    };
    fuzz_harness::Target::without_corpus("fuzz-partition-table")
        .seeds([seed(3, 1), seed(8, 1), seed(0, 1), seed(3, 0)])
        .words(["48", "60,63", "RequiredPartition"])
        .max_len(LENGTH)
        .run(|data| {
            let mut data = data.to_vec();
            data.resize(LENGTH, 0);
            let (ops, pieces) = data[1..].split_at(OPS);
            let mut image = Image::new(pieces, data[0] & 1 != 0);
            let before = image.partitions(&m);

            // As a caller does it
            let disk = std::fs::File::from(memfd_new(None).unwrap());
            disk.write_all_at(&image.0, 0).unwrap();
            let sector_size = [512, 0, 4096, 512][usize::from(data[0] >> 1 & 3)];
            let open = |is_read_only| {
                FdiskContext::from_fd(disk.as_fd(), "disk", is_read_only, sector_size)
            };
            let Ok(mut c) = open(data[0] & 8 != 0) else {
                return;
            };
            for op in ops.as_chunks::<OP>().0 {
                let _ = change(&mut c, op);
            }
            let after = c.partitions();
            if c.is_gpt() && c.write().is_ok() {
                let c = open(true).unwrap();
                assert!(c.is_gpt());
                assert_eq!(c.partitions(), after);
            }

            // The power can fail at any time.
            let (Some(before), Some(mut gpt)) = (before, Gpt::read(&image, &m, false)) else {
                return;
            };
            for op in ops.as_chunks::<OP>().0 {
                let _ = gpt.delete(op[2].into());
            }
            let after: Vec<_> = (0..gpt.len()).filter_map(|i| gpt.partition(i)).collect();
            let Ok(writes) = gpt.writes(&m) else { return };
            for (at, data) in writes {
                for n in [data.len() / 2, data.len()] {
                    let Some(place) = image.0.get_mut(at as usize..at as usize + n) else {
                        return;
                    };
                    place.copy_from_slice(&data[..n]);
                    let now = image.partitions(&m).expect("a valid table");
                    assert!(now == before || now == after);
                }
            }
        });
}
