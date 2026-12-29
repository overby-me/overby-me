//! Damaged disks, like `fuzz.c` of libblkid, see `fuzz-harness`.

use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;

use sd_basic::log::fuzz_setup_logging;
use sd_basic::memfd_util::memfd_new;

use crate::{Filter, Hints, PartitionFlags, Probe, SuperblockFlags, Usage};

/// Superblocks are at one of the ends of a disk. An input is a byte with options, and what is there.
const FRONT: usize = 0x12000;
const BACK: usize = 0x9000;

struct Input {
    disk: File,
    sector_size: u32,
    superblock_flags: SuperblockFlags,
    partition_flags: PartitionFlags,
}

impl Input {
    fn new(data: &[u8]) -> Self {
        let (options, data) = data.split_first().unwrap_or((&0, &[]));
        let (front, back) = data.split_at(data.len().min(FRONT));
        let has = |bit: u8| options >> bit & 1 != 0;
        // A floppy, some small disks, and one with all places where ZFS and Btrfs have a copy.
        let size = [1_474_560u64, 128 << 10, 4 << 20, 70 << 20][usize::from(options >> 6)];
        let disk = File::from(memfd_new(Some("disk")).unwrap());
        disk.set_len(size).unwrap();
        disk.write_all_at(front, 0).unwrap();
        disk.write_all_at(back, size - back.len() as u64).unwrap();
        disk.set_len(size).unwrap();
        Self {
            disk,
            sector_size: [0, 512, 2048, 4096][usize::from(options & 3)],
            superblock_flags: if has(2) {
                SuperblockFlags::all().difference(SuperblockFlags::BADCSUM)
            } else {
                SuperblockFlags::all()
            },
            partition_flags: if has(3) {
                PartitionFlags::ENTRY_DETAILS | PartitionFlags::MAGIC
            } else {
                PartitionFlags::all()
            },
        }
    }

    fn probe(&self) -> Probe<'_> {
        let mut pr = Probe::new(self.disk.as_fd(), 0, 0).unwrap();
        if self.sector_size != 0 {
            pr.set_sector_size(self.sector_size);
        }
        pr.enable_partitions(true);
        pr.set_superblock_flags(self.superblock_flags);
        pr.set_partition_flags(self.partition_flags);
        pr
    }
}

/// All that callers do with what was found.
fn look_at(pr: &mut Probe<'_>) {
    let values: Vec<_> = pr
        .values()
        .map(|(name, value)| (name, value.to_vec()))
        .collect();
    for (name, value) in values {
        let _ = (
            pr.lookup_text(name),
            pr.lookup_u64(name),
            pr.lookup_id128(name),
        );
        let _ = (
            crate::encode_string(&value, 256),
            crate::safe_string(&value, 256),
        );
    }
    if let Ok(Some(list)) = pr.partitions() {
        for p in &list.partitions {
            assert!(p.table < list.tables.len());
            let _ = (p.type_string(), p.type_uuid(), p.uuid(), p.name());
            let _ = list.is_extended(p);
        }
    }
}

fn seeds() -> Vec<Vec<u8>> {
    let with = |options: u8, pieces: &[(usize, &[u8])]| {
        let mut data = vec![0; 1 + FRONT];
        data[0] = options;
        for (at, piece) in pieces {
            data[1 + at..1 + at + piece.len()].copy_from_slice(piece);
        }
        data
    };
    let mut mbr = [0; 66];
    mbr[4] = 0x83;
    mbr[9] = 1;
    mbr[13] = 8;
    mbr[64..].copy_from_slice(b"\x55\xaa");
    let mut gpt = b"EFI PART\0\0\x01\0\x5c\0\0\0".to_vec();
    gpt.extend([0; 8]);
    for lba in [1u64, 8191, 34, 8158, 0, 0, 2] {
        gpt.extend(lba.to_le_bytes());
    }
    gpt.extend([128, 0, 0, 0, 128, 0, 0, 0]);
    let fat = b"\xeb\x3c\x90MSDOS5.0\0\x02\x04\x04\0\x02\0\x02\0\x40\xf8\x40\0";
    let mut seeds = vec![
        with(
            0x80,
            &[(
                0,
                b"hsqs\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x04\0\0\0",
            )],
        ),
        with(0x80, &[(0x8001, b"CD001")]),
        with(
            0x80,
            &[(0x438, b"\x53\xef"), (0x44c, b"\x01"), (0x458, b"\0\x01")],
        ),
        with(0xc0, &[(0x10040, b"_BHRfS_M")]),
        with(0x80, &[(0, b"XFSB\0\0\x10\0")]),
        with(0x00, &[(0, fat), (54, b"FAT16   "), (510, b"\x55\xaa")]),
        with(0x80, &[(0, b"\xeb\x76\x90EXFAT   "), (510, b"\x55\xaa")]),
        with(0x80, &[(0x400, b"\x10\x20\xf5\xf2")]),
        with(0x80, &[(0x400, b"\xe2\xe1\xf5\xe0")]),
        with(
            0x80,
            &[(4086, b"SWAPSPACE2"), (1024, b"\x01\0\0\0\xff\x01")],
        ),
        with(0x80, &[(0, b"LUKS\xba\xbe\0\x02")]),
        with(0x80, &[(0, b"verity\0\0\x01\0\0\0\x01\0\0\0")]),
        with(0x80, &[(446, &mbr)]),
        with(0x80, &[(446, &mbr), (512, &gpt), (1024, &[7; 128])]),
    ];
    // Those that `mkfs` makes are better.
    let directories = std::env::var("BLKID_IMAGES").unwrap_or_default();
    for directory in directories.split(':').filter(|d| !d.is_empty()) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let file = File::open(entry.unwrap().path()).unwrap();
            let size = file.metadata().unwrap().len();
            let mut data = vec![0x80; 1 + FRONT];
            let n = file.read_at(&mut data[1..], 0).unwrap();
            data.truncate(1 + n);
            if size > (FRONT + BACK) as u64 {
                data[0] = 0xc0;
                let mut back = vec![0; BACK];
                file.read_exact_at(&mut back, size - BACK as u64).unwrap();
                data.extend(back);
            }
            seeds.push(data);
        }
    }
    seeds
}

#[test]
#[ignore = "takes long"]
fn fuzz_disk() {
    fuzz_setup_logging();
    fuzz_harness::Target::without_corpus("fuzz-disk")
        .seeds(seeds())
        .max_len(1 + FRONT + BACK)
        .run(|data| {
            let input = Input::new(data);
            let mut pr = input.probe();
            if pr.do_safeprobe() == Ok(true) {
                look_at(&mut pr);
            }
            let mut pr = input.probe();
            pr.filter_superblocks_usage(Filter::NotIn, Usage::RAID);
            pr.filter_superblocks_type(Filter::NotIn, &["ext4", "vfat"]);
            if pr.do_fullprobe() == Ok(true) {
                look_at(&mut pr);
            }

            // Each thing by itself, and then without it, until nothing is left.
            let mut pr = input.probe();
            for n in 0.. {
                assert!(n < 1000, "what is found does not get less");
                if pr.do_probe() != Ok(true) {
                    break;
                }
                look_at(&mut pr);
                if pr.do_wipe(false).is_err() {
                    break;
                }
            }
        });
}

/// The kernel and udev rules pass on text from a disk.
#[test]
#[ignore = "takes long"]
fn fuzz_disk_names() {
    fuzz_setup_logging();
    fuzz_harness::Target::without_corpus("fuzz-disk-names")
        .seeds([
            "White space",
            "a/b\\x2f",
            "\u{e4}\u{20ac}\u{1f600}",
            "session_offset=2048",
        ])
        .max_len(512)
        .run(|data| {
            for size in [0, 1, 4, 5, 256, 4096] {
                let encoded = crate::encode_string(data, size);
                assert!(encoded.len() <= size, "{encoded:?} for {size}");
                let safe = crate::safe_string(data, size);
                assert!(safe.len() < size.max(1), "{safe:?} for {size}");
            }
            let _ = Hints::default().add(&fuzz_harness::text(data));
        });
}
