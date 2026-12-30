//! Compares every result with that of libblkid, on images and on damaged copies of them.
//!
//! `$LIBBLKID` is the library of util-linux 2.42, `$BLKID_IMAGES` a list of directories with images, separated by colons. Images of
//! what is long gone are made here.
//! See docs/TESTING.md for the other variables.

mod library;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use library::LibBlkid;
use sd_basic::memfd_util::memfd_new;
use sd_blkid::{Filter, PartitionFlags, PartitionList, Probe, SuperblockFlags, Usage};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Safe,
    Full,
    EachOne,
    Wipe,
}

/// What a probe is asked for
#[derive(Clone, Copy, Debug)]
pub struct Question {
    pub mode: Mode,
    pub offset: u64,
    pub size: u64,
    pub sector_size: u32,
    pub superblock_flags: SuperblockFlags,
    pub partition_flags: PartitionFlags,
    /// Without RAID, as udevd does it on removable disks
    pub no_raid: bool,
    pub session_offset: Option<u64>,
}

impl Question {
    const DEFAULT: Self = Self {
        mode: Mode::Safe,
        offset: 0,
        size: 0,
        sector_size: 0,
        superblock_flags: SuperblockFlags::all().difference(SuperblockFlags::BADCSUM),
        partition_flags: PartitionFlags::ENTRY_DETAILS.union(PartitionFlags::MAGIC),
        no_raid: false,
        session_offset: None,
    };
}

const RAW: [&str; 4] = ["SBMAGIC", "PTMAGIC", "UUID_RAW", "LABEL_RAW"];

/// A value as it is reported to the user: C has text only up to the first NUL.
pub fn write_value(out: &mut String, name: &str, data: &[u8]) {
    let data = if RAW.contains(&name) {
        data
    } else {
        data.split(|b| *b == 0).next().unwrap_or_default()
    };
    let _ = writeln!(out, "{name}={}", data.escape_ascii());
}

pub fn write_partition_table(out: &mut String, kind: &str, offset: u64, id: &str) {
    let _ = writeln!(out, "table {kind} at {offset} id '{id}'");
}

#[expect(clippy::too_many_arguments, reason = "one for each column")]
pub fn write_partition(
    out: &mut String,
    partno: i32,
    start: i64,
    size: i64,
    kind: i32,
    type_string: &str,
    flags: u64,
    uuid: &str,
    name: &str,
    table: &str,
) {
    let _ = writeln!(
        out,
        "{partno}: {start}+{size} type {kind:#x} '{type_string}' flags {flags:#x} uuid '{uuid}' name '{name}' in {table}"
    );
}

fn write_list(out: &mut String, list: &PartitionList) {
    if let Some(t) = list.tables.first() {
        write_partition_table(out, t.kind, t.offset, &t.id);
    }
    for p in &list.partitions {
        write_partition(
            out,
            p.partno,
            p.start.cast_signed(),
            p.size.cast_signed(),
            p.kind,
            &p.type_string().unwrap_or_default(),
            p.flags,
            p.uuid_string().unwrap_or_default(),
            &p.name().unwrap_or_default(),
            list.tables[p.table].kind,
        );
    }
}

/// Everything that our probe says, as text.
fn ours(fd: BorrowedFd<'_>, q: &Question) -> String {
    let mut out = String::new();
    let mut hints = sd_blkid::Hints::default();
    if let Some(offset) = q.session_offset {
        hints.add(&format!("session_offset={offset}")).unwrap();
    }
    let Ok(mut pr) = Probe::with_hints(fd, q.offset, q.size, hints) else {
        return "no device".to_owned();
    };
    if q.sector_size != 0 {
        pr.set_sector_size(q.sector_size);
    }
    pr.enable_partitions(true);
    pr.set_superblock_flags(q.superblock_flags);
    pr.set_partition_flags(q.partition_flags);
    if q.no_raid {
        pr.filter_superblocks_usage(Filter::NotIn, Usage::RAID);
    }
    let write_values = |out: &mut String, pr: &Probe<'_>| {
        for (name, data) in pr.values() {
            write_value(out, name, data);
        }
    };
    match q.mode {
        Mode::Safe | Mode::Full => {
            let result = if q.mode == Mode::Safe {
                pr.do_safeprobe()
            } else {
                pr.do_fullprobe()
            };
            let _ = writeln!(
                out,
                "result {}",
                result.map_or(-1, |found| i32::from(!found))
            );
            if result == Ok(true) {
                write_values(&mut out, &pr);
            }
            match pr.partitions() {
                Ok(Some(list)) => write_list(&mut out, &list),
                _ => out.push_str("no partitions\n"),
            }
        }
        Mode::EachOne | Mode::Wipe => {
            for _ in 0..200 {
                let result = pr.do_probe();
                let _ = writeln!(
                    out,
                    "result {}",
                    result.map_or(-1, |found| i32::from(!found))
                );
                if result != Ok(true) {
                    break;
                }
                write_values(&mut out, &pr);
                if q.mode == Mode::Wipe {
                    pr.do_wipe(false).unwrap();
                }
            }
        }
    }
    out
}

/// xorshift64*
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }
}

struct Image {
    name: String,
    file: File,
    size: u64,
    /// The sectors that have something in them, and what
    sectors: Vec<(u64, [u8; 512])>,
}

fn copy(path: &Path) -> Image {
    let source = File::open(path).unwrap();
    let size = source.metadata().unwrap().len();
    let file = File::from(memfd_new(Some("image")).unwrap());
    file.set_len(size).unwrap();
    let mut sectors = Vec::new();
    let mut chunk = vec![0; 1 << 20];
    let mut at = 0;
    while at < size {
        // Some have terabytes of nothing.
        // SAFETY: always sound.
        let data = unsafe { libc::lseek(source.as_raw_fd(), at as i64, libc::SEEK_DATA) };
        if data < 0 {
            break;
        }
        at = data as u64 & !511;
        let n = source.read_at(&mut chunk, at).unwrap();
        for (i, sector) in chunk[..n].chunks(512).enumerate() {
            if sector.iter().any(|b| *b != 0) {
                let at = at + i as u64 * 512;
                file.write_all_at(sector, at).unwrap();
                if let Ok(sector) = sector.try_into() {
                    sectors.push((at, sector));
                }
            }
        }
        at += n as u64;
    }
    Image {
        name: path.file_name().unwrap().to_string_lossy().into_owned(),
        file,
        size,
        sectors,
    }
}

/// `value` at `at`, for the images below
fn put(sector: &mut [u8], at: usize, value: &[u8]) {
    sector[at..at + value.len()].copy_from_slice(value);
}

fn from_pieces(name: &str, size: u64, pieces: &[(u64, Vec<u8>)]) -> Image {
    let file = File::from(memfd_new(Some("image")).unwrap());
    file.set_len(size).unwrap();
    for (at, data) in pieces {
        file.write_all_at(data, *at).unwrap();
    }
    let sectors = (0..size / 512).filter_map(|i| {
        let mut sector = [0; 512];
        file.read_exact_at(&mut sector, i * 512).unwrap();
        (sector != [0; 512]).then_some((i * 512, sector))
    });
    let sectors = sectors.collect();
    Image {
        name: name.to_owned(),
        file,
        size,
        sectors,
    }
}

/// What nobody has a program for any more: as little of each as libblkid looks at.
fn handmade() -> Vec<Image> {
    const SIZE: u64 = 4 << 20;
    let id: Vec<u8> = (1..=16).collect();
    let superblock = |len: usize, fields: &[(usize, &[u8])]| {
        let mut sb = vec![0; len];
        for (at, value) in fields {
            put(&mut sb, *at, value);
        }
        sb
    };
    let lvm1 = superblock(
        172,
        &[(0, b"HM\x01\0"), (44, b"0123456789abcdefghijklmnopqrstuv")],
    );
    let proxy = superblock(40, &[(0, b"DRBDdlh*\x01"), (16, &id)]);
    let mut stratis = superblock(
        512,
        &[
            (4, b"!Stra0tis\x86\xff\x02^\x41rh"),
            (20, &2048u64.to_le_bytes()),
            (32, b"0123456789abcdef0123456789abcdef"),
            (64, b"fedcba98765432100123456789abcdef"),
            (120, &1_700_000_000u64.to_le_bytes()),
        ],
    );
    let crc = crc(0x82f6_3b78, &stratis[4..]);
    put(&mut stratis, 0, &crc.to_le_bytes());
    let mut backup = vec![0; 512 * 8];
    backup.extend_from_slice(&stratis);
    let exfs = superblock(
        512,
        &[
            (0, b"EXFS"),
            (4, &4096u32.to_be_bytes()),
            (8, &1000u64.to_be_bytes()),
            (32, &id),
            (80, &1u32.to_be_bytes()),
            (84, &600u32.to_be_bytes()),
            (88, &2u32.to_be_bytes()),
            (102, &512u16.to_be_bytes()),
            (104, &256u16.to_be_bytes()),
            (108, b"label"),
            (120, &[12, 9, 8, 4]),
        ],
    );
    let ext4dev = superblock(
        1024,
        &[
            (4, &4096u32.to_le_bytes()),
            (56, b"\x53\xef"),
            (76, &1u32.to_le_bytes()),
            (96, &0x42u32.to_le_bytes()),
            (104, &id),
            (120, b"label"),
            (352, &4u32.to_le_bytes()),
        ],
    );
    let gfs = superblock(
        512,
        &[
            (0, b"\x01\x16\x19\x70"),
            (24, &1309u32.to_be_bytes()),
            (28, &1401u32.to_be_bytes()),
            (160, b"cluster:name"),
            (256, &id),
        ],
    );
    let ocfs = superblock(
        1024,
        &[
            // Where libblkid looks for it, which is where the versions are.
            (0, b"OracleCFS"),
            (136, b"/mount"),
            (264, &[6]),
            (512 + 48, b"label"),
            (512 + 112, &[5]),
            (512 + 114, &id),
        ],
    );
    let sysv = |magic: [u8; 4]| superblock(512, &[(440, b"name"), (504, &magic)]);
    let xenix = superblock(1100, &[(632, b"name"), (1024, b"\x2b\x55\x44")]);

    let entry = |kind: u8, start: u32, size: u32| {
        let mut e = vec![0, 0, 0, 0, kind, 0, 0, 0];
        e.extend_from_slice(&start.to_le_bytes());
        e.extend_from_slice(&size.to_le_bytes());
        e
    };
    let mbr = |kind: u8| {
        superblock(
            512,
            &[
                (440, b"\x78\x56\x34\x12"),
                (446, &entry(kind, 64, 4096)),
                (462, &entry(0x83, 4160, 1000)),
                (510, b"\x55\xaa"),
            ],
        )
    };
    let bsd = |offset: u32| {
        let mut label = superblock(
            404,
            &[
                (0, b"\x57\x45\x56\x82"),
                (138, &8u16.to_le_bytes()),
                (
                    148,
                    &[
                        &1000u32.to_le_bytes()[..],
                        &offset.to_le_bytes(),
                        &[0; 4],
                        &[7],
                    ]
                    .concat(),
                ),
                (
                    164,
                    &[
                        &500u32.to_le_bytes()[..],
                        &(offset + 1000).to_le_bytes(),
                        &[0; 4],
                        &[1],
                    ]
                    .concat(),
                ),
                (180, &[&4096u32.to_le_bytes()[..], &[0; 8]].concat()),
            ],
        );
        let words = label.as_chunks::<2>().0;
        let sum = words.iter().fold(0, |sum, w| sum ^ u16::from_le_bytes(*w));
        put(&mut label, 136, &sum.to_le_bytes());
        label
    };
    let slices = |first: usize, slices: &[(u16, u16, u32, u32)]| {
        let mut out = vec![0; first];
        for (tag, flags, start, size) in slices {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&flags.to_le_bytes());
            out.extend_from_slice(&start.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
        }
        out.resize(512, 0);
        out
    };
    let solaris = {
        let mut label = slices(
            72,
            &[
                (2, 0, 10, 100),
                (5, 0, 0, 4096),
                (3, 1, 200, 100),
                (7, 0, 9000, 1),
            ],
        );
        put(&mut label, 12, b"\xee\xde\x0d\x60\x01");
        put(&mut label, 30, &5u16.to_le_bytes());
        label
    };
    let unixware = {
        let mut label = slices(
            216,
            &[(5, 0x200, 0, 4096), (2, 0x200, 100, 100), (4, 0, 300, 10)],
        );
        put(&mut label, 4, b"\x0d\x60\xe5\xca");
        put(&mut label, 156, &0x600d_deeeu32.to_le_bytes());
        label
    };
    let ultrix = superblock(
        72,
        &[
            (0, &0x0003_2957u32.to_le_bytes()),
            (4, &[1]),
            (
                8,
                &[&100u32.to_le_bytes()[..], &50u32.to_le_bytes()].concat(),
            ),
            (
                24,
                &[&(-1i32).to_le_bytes()[..], &500u32.to_le_bytes()].concat(),
            ),
        ],
    );
    let nested = 64 * 512;
    // Two disks with the same magic of UnixWare: where it belongs, and where libblkid looks for it.
    let misplaced = (nested + (14 << 10) + 14838, b"\x0d\x60\xe5\xca".to_vec());
    let in_partition =
        |kind, at: u64, label: &[u8]| vec![(0, mbr(kind)), (nested + at, label.to_vec())];

    vec![
        from_pieces("DM_snapshot_cow", SIZE, &[(0, b"SnAp".to_vec())]),
        from_pieces("DM_integrity", SIZE, &[(0, b"integrt\0\x03".to_vec())]),
        from_pieces("LVM1_member", SIZE, &[(0, lvm1)]),
        from_pieces("drbdproxy_datalog", SIZE, &[(0, proxy)]),
        from_pieces("stratis", SIZE, &[(512, stratis)]),
        from_pieces("stratis-backup", SIZE, &[(512, backup)]),
        from_pieces("exfs", SIZE, &[(0, exfs)]),
        from_pieces("ext4dev", SIZE, &[(1024, ext4dev)]),
        from_pieces("ReFS", SIZE, &[(0, b"\0\0\0ReFS\0".to_vec())]),
        from_pieces("gfs", 32 << 20, &[(64 << 10, gfs)]),
        from_pieces("ocfs", 16 << 20, &[(8 << 10, ocfs)]),
        from_pieces("oracleasm", SIZE, &[(32, b"ORCLDISKlabel".to_vec())]),
        from_pieces("sysv", SIZE, &[(512, sysv([0x20, 0x7e, 0x18, 0xfd]))]),
        from_pieces(
            "sysv-big",
            SIZE,
            &[(15 * 1024 + 512, sysv([0xfd, 0x18, 0x7e, 0x20]))],
        ),
        from_pieces("xenix", SIZE, &[(1024, xenix)]),
        from_pieces("aix", SIZE, &[(0, b"\xc9\xc2\xd4\xc1".to_vec())]),
        from_pieces("ultrix", SIZE, &[(16384 - 72, ultrix)]),
        from_pieces("bsd-64", SIZE, &[(64, bsd(20))]),
        from_pieces("freebsd", SIZE, &in_partition(0xa5, 512, &bsd(64))),
        from_pieces("freebsd-relative", SIZE, &in_partition(0xa5, 512, &bsd(0))),
        from_pieces("netbsd", SIZE, &in_partition(0xa9, 512, &bsd(100))),
        from_pieces("openbsd", SIZE, &in_partition(0xa6, 64, &bsd(100))),
        from_pieces("solaris", SIZE, &in_partition(0x82, 512, &solaris)),
        from_pieces(
            "minix-nested",
            SIZE,
            &in_partition(0x81, 0, &{
                let mut table = mbr(0x81);
                put(&mut table, 446, &entry(0x81, 100, 200));
                table
            }),
        ),
        from_pieces("unixware", SIZE, &in_partition(0x63, 29 * 512, &unixware)),
        from_pieces(
            "unixware-misplaced",
            SIZE,
            &[in_partition(0x63, 29 * 512, &unixware), vec![misplaced]].concat(),
        ),
    ]
}

fn images() -> Vec<Image> {
    let dirs = std::env::var("BLKID_IMAGES").unwrap_or_default();
    let mut paths: Vec<PathBuf> = dirs
        .split(':')
        .filter(|dir| !dir.is_empty())
        .flat_map(|dir| fs::read_dir(dir).unwrap())
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    let only = std::env::var("ONLY").unwrap_or_default();
    // To share the work between processes, which each take one of `$PARTS`.
    let (part, parts) = (number("PART", 0), number("PARTS", 1));
    let files = paths
        .iter()
        .zip(0..)
        .filter(|(p, i)| p.to_string_lossy().contains(&only) && i % parts == part)
        .map(|(p, _)| copy(p));
    let handmade = handmade()
        .into_iter()
        .filter(|i| part == 0 && i.name.contains(&only));
    files.chain(handmade).collect()
}

fn number(variable: &str, default: u64) -> u64 {
    std::env::var(variable).map_or(default, |n| n.parse().unwrap())
}

/// Counts what the C library found, since cases where both find nothing say little.
#[derive(Default, Debug)]
struct Counts {
    cases: usize,
    found: usize,
    nothing: usize,
    errors: usize,
    different: usize,
    /// The types that the C library found
    kinds: BTreeSet<String>,
}

fn compare(lib: &LibBlkid, image: &Image, q: &Question, counts: &mut Counts, what: &str) {
    let fd = image.file.as_fd();
    let c = lib.ask(fd, q);
    let own = ours(fd, q);
    counts.cases += 1;
    match c.lines().next() {
        Some("result 0") => counts.found += 1,
        Some("result 1") => counts.nothing += 1,
        _ => counts.errors += 1,
    }
    let kinds = c.lines().filter_map(|line| {
        let table = line
            .strip_prefix("PTTYPE=")
            .map(|kind| format!("table {kind}"));
        let nested = || {
            line.rsplit_once(" in ")
                .map(|(_, kind)| format!("table {kind}"))
        };
        line.strip_prefix("TYPE=")
            .map(str::to_owned)
            .or(table)
            .or_else(nested)
    });
    counts.kinds.extend(kinds);
    if c == own {
        return;
    }
    counts.different += 1;
    if counts.different <= 20 {
        eprintln!("=== {} {what} {q:?}", image.name);
        let (c, own): (Vec<_>, Vec<_>) = (c.lines().collect(), own.lines().collect());
        for line in c.iter().filter(|l| !own.contains(l)) {
            eprintln!("  C:    {line}");
        }
        for line in own.iter().filter(|l| !c.contains(l)) {
            eprintln!("  ours: {line}");
        }
        if let Ok(dir) = std::env::var("KEEP") {
            let path = format!("{dir}/{}.{}", image.name, counts.different);
            let mut out = File::create(path).unwrap();
            let mut copy = image.file.try_clone().unwrap();
            std::io::Seek::rewind(&mut copy).unwrap();
            std::io::copy(&mut copy, &mut out).unwrap();
        }
    }
}

fn finish(counts: &Counts) {
    println!("{counts:?}");
    assert_eq!(counts.different, 0, "{counts:?}");
    assert!(counts.found > 0, "nothing was found at all: {counts:?}");
}

/// All kinds of questions about an image as it is
fn ask_everything(lib: &LibBlkid, image: &Image, counts: &mut Counts) {
    let d = Question::DEFAULT;
    let bad = SuperblockFlags::all();
    let mut questions = vec![
        d,
        Question {
            mode: Mode::Full,
            ..d
        },
        Question {
            mode: Mode::EachOne,
            ..d
        },
        Question {
            superblock_flags: bad,
            ..d
        },
        Question {
            superblock_flags: bad,
            mode: Mode::EachOne,
            ..d
        },
        Question {
            superblock_flags: SuperblockFlags::default(),
            partition_flags: PartitionFlags::empty(),
            ..d
        },
        Question {
            superblock_flags: SuperblockFlags::empty(),
            ..d
        },
        Question {
            partition_flags: PartitionFlags::all(),
            ..d
        },
        Question { no_raid: true, ..d },
        Question {
            session_offset: Some(2048 * 16),
            ..d
        },
    ];
    for sector_size in [1024, 2048, 4096] {
        questions.push(Question { sector_size, ..d });
    }
    for size in [1024, 4096, 1440 * 1024, 1440 * 1024 + 512, image.size - 1] {
        questions.push(Question { size, ..d });
    }
    // Behind the end libblkid still finds what is before it, see docs/DEVIATIONS.md.
    let offsets = [512, 1024, 4096, 1 << 20, image.size];
    for offset in offsets.into_iter().filter(|at| *at <= image.size) {
        questions.push(Question { offset, ..d });
    }
    for q in questions {
        compare(lib, image, &q, counts, "as it is");
    }
}

/// The images as they are, with all kinds of questions.
#[test]
#[ignore = "needs $LIBBLKID, and images in $BLKID_IMAGES"]
fn same_answers_for_images() {
    let lib = LibBlkid::load();
    let mut counts = Counts::default();
    for image in images() {
        ask_everything(&lib, &image, &mut counts);
        let q = Question {
            offset: image.size + 512,
            ..Question::DEFAULT
        };
        let nothing = ours(image.file.as_fd(), &q);
        assert_eq!(nothing, "result 1\nno partitions\n");
    }
    finish(&counts);
}

/// All images below a directory, of which many are compressed.
fn find_images(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() && !path.is_symlink() {
            find_images(&path, found);
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy();
        let plain = [".gz", ".bz2", ".xz"]
            .iter()
            .find_map(|end| name.strip_suffix(end));
        let plain = plain.unwrap_or(&name);
        if ["image", ".img", ".raw", ".orig", "image.tar", ".img.tar"]
            .iter()
            .any(|end| plain.ends_with(end))
            // Of util-linux' fuzzer for libblkid
            || name.starts_with("oss-fuzz-")
        {
            found.push(path);
        }
    }
}

fn unpack(path: &Path, dir: &Path) -> Vec<Image> {
    let name = path.to_str().unwrap();
    let program = match path.extension().and_then(|e| e.to_str()) {
        Some("gz") => "gzip",
        Some("bz2") => "bzip2",
        Some("xz") => "xz",
        _ => "cat",
    };
    let command = if name.contains(".tar.") {
        "tar --extract --sparse --file \"$1\" --directory \"$2\" --use-compress-program=\"$0\""
    } else if program == "cat" {
        "cp \"$1\" \"$2/image\""
    } else {
        "\"$0\" -dc \"$1\" | cp --sparse=always /dev/stdin \"$2/image\""
    };
    let _ = fs::remove_dir_all(dir);
    fs::create_dir(dir).unwrap();
    let status = Command::new("sh")
        .args(["-c", command, program])
        .args([path, dir])
        .status()
        .unwrap();
    assert!(status.success(), "{name}");
    let files = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    let mut files: Vec<_> = files.filter(|p| p.is_file()).collect();
    files.sort();
    let short: PathBuf = path.components().rev().take(2).collect();
    let short: PathBuf = short.components().rev().collect();
    let mut images: Vec<_> = files.iter().map(|p| copy(p)).collect();
    for image in &mut images {
        image.name = short.to_string_lossy().replace('/', "-");
    }
    images
}

/// Broken file systems from the tests of the programs that check them: `$DAMAGED_IMAGES` is a list of directories with their sources. What matters is that
/// ours refuses the same ones, and never crashes.
#[test]
#[ignore = "needs $LIBBLKID, and the sources of others in $DAMAGED_IMAGES"]
fn same_answers_for_the_images_of_others() {
    let lib = LibBlkid::load();
    let dir = std::env::temp_dir().join(format!("damaged-images-{}", std::process::id()));
    let mut all = Counts::default();
    let sources = std::env::var("DAMAGED_IMAGES").expect("$DAMAGED_IMAGES is not set");
    for source in sources.split(':') {
        let mut paths = Vec::new();
        find_images(Path::new(source), &mut paths);
        paths.sort();
        let (mut n, mut accepted) = (0, 0);
        for image in paths.iter().flat_map(|p| unpack(p, &dir)) {
            n += 1;
            if image.size < 1024 {
                continue;
            }
            ask_everything(&lib, &image, &mut all);
            let own = ours(image.file.as_fd(), &Question::DEFAULT);
            accepted += usize::from(own.starts_with("result 0"));
        }
        println!("{source}: {n} images, something is found on {accepted}");
        assert!(n > 0);
    }
    fs::remove_dir_all(&dir).unwrap();
    finish(&all);
}

/// Wipes one signature after the other until nothing is left, and compares the images as well.
#[test]
#[ignore = "needs $LIBBLKID, and images in $BLKID_IMAGES"]
fn same_wipes() {
    let lib = LibBlkid::load();
    let mut counts = Counts::default();
    for image in images() {
        let other = File::from(memfd_new(Some("other")).unwrap());
        other.set_len(image.size).unwrap();
        for (at, sector) in &image.sectors {
            other.write_all_at(sector, *at).unwrap();
        }
        let q = Question {
            mode: Mode::Wipe,
            superblock_flags: SuperblockFlags::MAGIC | SuperblockFlags::BADCSUM,
            partition_flags: PartitionFlags::MAGIC,
            ..Question::DEFAULT
        };
        let (c, own) = (lib.ask(image.file.as_fd(), &q), ours(other.as_fd(), &q));
        counts.cases += 1;
        counts.found += usize::from(c.starts_with("result 0"));
        let (mut a, mut b) = ([0; 512], [0; 512]);
        let same = image.sectors.iter().all(|(at, _)| {
            image.file.read_exact_at(&mut a, *at).unwrap();
            other.read_exact_at(&mut b, *at).unwrap();
            a == b
        });
        if c != own || !same {
            counts.different += 1;
            eprintln!("=== {} same image: {same}\nC:\n{c}ours:\n{own}", image.name);
        }
    }
    finish(&counts);
}

/// Changes a few places, and returns the sectors that have to be restored.
fn damage(image: &Image, others: &[Image], random: &mut Random) -> Vec<u64> {
    let mut changed = Vec::new();
    if image.sectors.is_empty() {
        return changed;
    }
    // Superblocks are at one of the ends.
    let is_near_end = |at: u64| at < 132 * 1024 || at + (1 << 20) > image.size;
    for _ in 0..=random.below(4) {
        let picks = [0; 16].map(|_| random.pick(&image.sectors).0);
        let near = picks.into_iter().find(|at| is_near_end(*at));
        let at = near.filter(|_| random.below(4) != 0).unwrap_or(picks[0]);
        let (at, mut sector) = if random.below(8) == 0 {
            // A piece of another image, where that has it.
            let other = &others[random.below(others.len())];
            if other.sectors.is_empty() {
                continue;
            }
            random.pick(&other.sectors)
        } else {
            let mut sector = [0; 512];
            image.file.read_exact_at(&mut sector, at).unwrap();
            (at, sector)
        };
        if at + 512 > image.size {
            continue;
        }
        for _ in 0..random.below(4) {
            let len = random.pick(&[1usize, 1, 2, 4, 8]);
            let i = random.below(512 / len) * len;
            let values = [
                0,
                1,
                0x7f,
                0x80,
                0xff,
                512,
                1 << 12,
                1 << 31,
                1 << 63,
                u64::MAX,
            ];
            let value = match random.below(4) {
                0 => random.next(),
                1 => random.below(64) as u64,
                2 => 1 << random.below(64),
                _ => random.pick(&values),
            };
            let bytes = if random.below(2) == 0 {
                value.to_le_bytes()
            } else {
                let mut bytes = value.to_be_bytes();
                bytes.rotate_left(8 - len);
                bytes
            };
            sector[i..i + len].copy_from_slice(&bytes[..len]);
        }
        image.file.write_all_at(&sector, at).unwrap();
        changed.push(at);
    }
    changed
}

#[test]
#[ignore = "needs $LIBBLKID, and images in $BLKID_IMAGES"]
fn same_answers_for_damaged_images() {
    let lib = LibBlkid::load();
    let mut random = Random(number("SEED", 1) | 1 << 40);
    let mut counts = Counts::default();
    let all = images();
    for image in &all {
        let original: std::collections::BTreeMap<u64, [u8; 512]> =
            image.sectors.iter().copied().collect();
        for round in 0..number("ROUNDS", 100) {
            let changed = damage(image, &all, &mut random);
            let q = Question {
                mode: random.pick(&[Mode::Safe, Mode::Safe, Mode::Full, Mode::EachOne]),
                // Behind a wrong checksum nothing else of a damaged one would be looked at.
                superblock_flags: if random.below(4) == 0 {
                    Question::DEFAULT.superblock_flags
                } else {
                    SuperblockFlags::all()
                },
                sector_size: random.pick(&[0, 0, 0, 512, 2048, 4096]),
                size: match random.below(8) {
                    0 => image.size - random.below(image.size as usize / 2) as u64,
                    1 => image.size / 2 & !511,
                    _ => 0,
                },
                partition_flags: random
                    .pick(&[PartitionFlags::all(), Question::DEFAULT.partition_flags]),
                ..Question::DEFAULT
            };
            compare(
                &lib,
                image,
                &q,
                &mut counts,
                &format!("round {round}, changed {changed:?}"),
            );
            for at in changed {
                let sector = original.get(&at).unwrap_or(&[0; 512]);
                image.file.write_all_at(sector, at).unwrap();
            }
        }
    }
    finish(&counts);
}

/// What `mkfs` leaves free is random on an encrypted volume, so there can be anything.
#[test]
#[ignore = "needs $LIBBLKID, and images in $BLKID_IMAGES"]
fn same_answers_in_noise() {
    let lib = LibBlkid::load();
    let mut counts = Counts::default();
    let mut random = Random(number("SEED", 5));
    let q = Question::DEFAULT;
    for image in images() {
        let fd = image.file.as_fd();
        let first_line = |text: &str| text.lines().next().map(str::to_owned);
        let before = first_line(&ours(fd, &q));
        let mut lost = 0;
        for round in 0..number("NOISE", 2) {
            let noise: Vec<u8> = (0..image.size / 8)
                .flat_map(|_| random.next().to_le_bytes())
                .collect();
            image.file.write_all_at(&noise, 0).unwrap();
            for (at, sector) in &image.sectors {
                image.file.write_all_at(sector, *at).unwrap();
            }
            compare(&lib, &image, &q, &mut counts, &format!("in noise {round}"));
            lost += u32::from(first_line(&ours(fd, &q)) != before);
        }
        if lost > 0 {
            println!("{}: {lost} times another result", image.name);
        }
    }
    finish(&counts);
}

/// Finds the sectors that matter, and then the bytes in them, and tries all values for these. Random damage seldom hits a limit.
#[test]
#[ignore = "needs $LIBBLKID, images in $BLKID_IMAGES, and $STEP"]
fn same_answers_for_every_byte() {
    let step = number("STEP", 0) as usize;
    if step == 0 {
        println!("this takes hours, skipping without $STEP");
        return;
    }
    let lib = LibBlkid::load();
    let mut counts = Counts::default();
    let q = Question {
        superblock_flags: SuperblockFlags::all(),
        ..Question::DEFAULT
    };
    let mut bytes = 0;
    for image in images() {
        let fd = image.file.as_fd();
        let before = lib.ask(fd, &q);
        let mut places: BTreeSet<u64> = image.sectors.iter().map(|(at, _)| *at).collect();
        places.extend((0..140u64).map(|i| i * 512));
        places.extend(
            (1..40u64)
                .filter_map(|i| (image.size / 512).checked_sub(i))
                .map(|i| i * 512),
        );
        places.retain(|at| at + 512 <= image.size);
        for at in places {
            let mut sector = [0; 512];
            image.file.read_exact_at(&mut sector, at).unwrap();
            image.file.write_all_at(&sector.map(|b| !b), at).unwrap();
            let matters = lib.ask(fd, &q) != before;
            image.file.write_all_at(&sector, at).unwrap();
            if !matters {
                continue;
            }
            for (i, original) in (at..).zip(sector) {
                let mut try_values = |values: &mut dyn Iterator<Item = u8>| {
                    let mut matters = false;
                    for value in values {
                        image.file.write_all_at(&[value], i).unwrap();
                        matters |= lib.ask(fd, &q) != before;
                        compare(
                            &lib,
                            &image,
                            &q,
                            &mut counts,
                            &format!("byte {i} is {value}"),
                        );
                    }
                    image.file.write_all_at(&[original], i).unwrap();
                    matters
                };
                if try_values(&mut [!original, original ^ 1, original ^ 0x80].into_iter()) {
                    bytes += 1;
                    try_values(&mut (0..=255).step_by(step));
                }
            }
        }
    }
    println!("{bytes} bytes matter");
    finish(&counts);
}

/// Tables with random entries and right checksums, which damaged copies do not have.
#[test]
#[ignore = "needs $LIBBLKID"]
fn same_answers_for_random_partition_tables() {
    let lib = LibBlkid::load();
    let mut random = Random(number("SEED", 1) | 1 << 40);
    let mut counts = Counts::default();
    for round in 0..number("ROUNDS", 100) * 20 {
        let size = random.pick(&[1u64 << 20, 4 << 20, 64 << 20]);
        let file = File::from(memfd_new(Some("table")).unwrap());
        file.set_len(size).unwrap();
        let sector_size = random.pick(&[512u32, 512, 1024, 2048, 4096]);
        let kind = random.below(3);
        if kind > 0 {
            write_gpt(&file, size, sector_size, kind == 2, &mut random);
        }
        if kind < 2 {
            write_mbr(&file, 0, size, 0, kind == 1, &mut random);
        }
        let image = Image {
            name: format!("table {round}"),
            file,
            size,
            sectors: Vec::new(),
        };
        let q = Question {
            sector_size,
            mode: random.pick(&[Mode::Safe, Mode::Full]),
            partition_flags: random
                .pick(&[PartitionFlags::all(), Question::DEFAULT.partition_flags]),
            ..Question::DEFAULT
        };
        compare(&lib, &image, &q, &mut counts, "");
    }
    finish(&counts);
}

fn write_mbr(file: &File, at: u64, size: u64, depth: u32, protective: bool, random: &mut Random) {
    let mut sector = [0; 512];
    sector[440..444].copy_from_slice(&(random.next() as u32).to_le_bytes());
    sector[510..].copy_from_slice(&[0x55, 0xaa]);
    let sectors = size / 512;
    for i in 0..4 {
        if random.below(3) == 0 {
            continue;
        }
        let kinds = [
            0x83, 0x05, 0x0f, 0x85, 0xa5, 0xa6, 0xa9, 0x63, 0x82, 0x81, 0x07, 0x0c, 0xee,
        ];
        let kind = if protective && i == 0 {
            0xee
        } else {
            random.pick(&kinds[..12])
        };
        let start = random.below(sectors as usize) as u64;
        let len = random.below((sectors - start) as usize + 10) as u32;
        let entry = &mut sector[446 + i * 16..][..16];
        entry[0] = random.pick(&[0, 0x80]);
        entry[4] = kind;
        entry[8..12].copy_from_slice(&(start as u32).to_le_bytes());
        entry[12..].copy_from_slice(&len.to_le_bytes());
        if depth < 4 && start != 0 && matches!(kind, 0x05 | 0x0f | 0x85 | 0x81) {
            let next = at + start * 512;
            write_mbr(file, next, u64::from(len) * 512, depth + 1, false, random);
        }
    }
    let _ = file.write_all_at(&sector, at);
}

fn crc(polynomial: u32, data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |crc, b| {
        (0..8).fold(crc ^ u32::from(*b), |c, _| {
            c >> 1 ^ if c & 1 != 0 { polynomial } else { 0 }
        })
    })
}

fn crc32(data: &[u8]) -> u32 {
    crc(0xedb8_8320, data)
}

fn write_gpt(file: &File, size: u64, sector_size: u32, with_mbr: bool, random: &mut Random) {
    let ssz = u64::from(sector_size);
    let count = random.pick(&[128u32, 128, 4, 200, 256]);
    let last = size / ssz - 1;
    let entry_sectors = (u64::from(count) * 128).div_ceil(ssz);
    let mut entries = vec![0; count as usize * 128];
    for entry in entries.chunks_exact_mut(128) {
        if random.below(3) == 0 {
            entry[..32]
                .iter_mut()
                .for_each(|b| *b = random.next() as u8);
            let start = random.below(last as usize + 3) as u64;
            let end = start
                .wrapping_add(random.below(1000) as u64)
                .wrapping_sub(5);
            entry[32..40].copy_from_slice(&start.to_le_bytes());
            entry[40..48].copy_from_slice(&end.to_le_bytes());
            entry[48..56].copy_from_slice(&random.next().to_le_bytes());
            for unit in entry[56..128].chunks_exact_mut(2).take(random.below(37)) {
                let c = random.pick(&[0x20u16, 0x41, 0xfc, 0x20ac, 0xd83d, 0xde00, 0xffff, 0x0a]);
                unit.copy_from_slice(&c.to_le_bytes());
            }
        }
    }
    for (lba, other, entries_lba) in [(1, last, 2), (last, 1, last - entry_sectors)] {
        if random.below(8) == 0 {
            continue;
        }
        let mut h = vec![0; sector_size as usize];
        h[..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        let header_size = random.pick(&[92u32, 92, 92, 100, 512]);
        h[12..16].copy_from_slice(&header_size.to_le_bytes());
        h[24..32].copy_from_slice(&u64::to_le_bytes(lba));
        h[32..40].copy_from_slice(&u64::to_le_bytes(other));
        h[40..48].copy_from_slice(&(2 + entry_sectors).to_le_bytes());
        h[48..56].copy_from_slice(&(last - entry_sectors - 1).to_le_bytes());
        h[56..72].iter_mut().for_each(|b| *b = random.next() as u8);
        h[72..80].copy_from_slice(&u64::to_le_bytes(entries_lba));
        h[80..84].copy_from_slice(&count.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&crc32(&entries).to_le_bytes());
        let crc = crc32(&h[..header_size as usize]);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        let _ = file.write_all_at(&h, lba * ssz);
        let _ = file.write_all_at(&entries, entries_lba * ssz);
    }
    if with_mbr {
        let mut mbr = [0; 512];
        mbr[446 + 4] = 0xee;
        mbr[446 + 8] = 1;
        mbr[446 + 12..446 + 16].copy_from_slice(&(last as u32).to_le_bytes());
        mbr[510..].copy_from_slice(&[0x55, 0xaa]);
        file.write_all_at(&mbr, 0).unwrap();
    }
}

/// What udevd does with each device, in turns. Only an optimized build says something.
#[test]
#[ignore = "needs $LIBBLKID, and images in $BLKID_IMAGES"]
fn speed() {
    let lib = LibBlkid::load();
    let q = Question {
        superblock_flags: SuperblockFlags::default()
            | SuperblockFlags::FSINFO
            | SuperblockFlags::USAGE
            | SuperblockFlags::VERSION,
        partition_flags: PartitionFlags::ENTRY_DETAILS,
        ..Question::DEFAULT
    };
    let mut ratios = Vec::new();
    let mut totals = [Duration::ZERO; 2];
    for image in images() {
        let fd = image.file.as_fd();
        let median = |ask: &dyn Fn() -> String| {
            let mut times: Vec<_> = (0..101)
                .map(|_| {
                    let start = Instant::now();
                    std::hint::black_box(ask());
                    start.elapsed()
                })
                .collect();
            times.sort();
            times[50]
        };
        let (c, own) = (median(&|| lib.ask(fd, &q)), median(&|| ours(fd, &q)));
        totals[0] += c;
        totals[1] += own;
        ratios.push(own.as_secs_f64() / c.as_secs_f64());
        println!("{}: C {c:?}, ours {own:?}", image.name);
    }
    ratios.sort_by(f64::total_cmp);
    println!(
        "sum of the medians: C {:?}, ours {:?}",
        totals[0], totals[1]
    );
    println!(
        "ours to C: median {:.2}, from {:.2} to {:.2}",
        ratios[ratios.len() / 2],
        ratios[0],
        ratios[ratios.len() - 1]
    );
}

/// Labels as file names and as text for people
#[test]
#[ignore = "needs $LIBBLKID"]
fn same_encodings() {
    let lib = LibBlkid::load();
    let mut random = Random(number("SEED", 1) | 1 << 40);
    let mut different = 0;
    let rounds = number("ROUNDS", 100) * 500;
    for _ in 0..rounds {
        let text: Vec<u8> = (0..random.below(40))
            .flat_map(|_| match random.below(8) {
                0 => vec![random.next() as u8],
                1 => vec![random.pick(b" \t\n\x0b\\/x_\x01\x7f")],
                2 => {
                    let c = random.below(0x11_0000) as u32;
                    char::from_u32(c).unwrap_or('a').to_string().into_bytes()
                }
                3 => "ä€😀\u{fdd0}\u{ffff}\u{1fffe}".as_bytes().to_vec(),
                _ => vec![b'a' + random.below(26) as u8],
            })
            .filter(|b| *b != 0)
            .collect();
        let size = random.pick(&[256, 256, 20, 5]);
        let (safe, encoded) = lib.encodings(&text, size);
        if encoded.is_some_and(|e| e != sd_blkid::encode_string(&text, size))
            || safe != sd_blkid::safe_string(&text, size)
        {
            different += 1;
            eprintln!("{} in {size}: {safe}", text.escape_ascii());
        }
    }
    println!("{rounds} strings");
    assert_eq!(different, 0);
}
