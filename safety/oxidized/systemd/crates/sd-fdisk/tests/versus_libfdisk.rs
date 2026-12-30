//! Takes the same steps with libfdisk and with ours, and compares every result and all bytes of the images.
//!
//! `$LIBFDISK` is the library of util-linux 2.42. `$ROUNDS` and `$SEED` say how many images there are, and which ones.
//! With `$FDISK_DEVICES`, a list of block devices that may be overwritten, the same is done on them.

mod library;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;

use library::{LibFdisk, Theirs};
use sd_basic::id128::Id128;
use sd_basic::memfd_util::memfd_new;
use sd_fdisk::{FdiskContext, FdiskPartition, fdisk_partname};

#[derive(Debug, PartialEq, Eq)]
pub struct State {
    has_label: bool,
    is_gpt: bool,
    sector_size: u64,
    grain: u64,
    first_lba: u64,
    last_lba: u64,
    sectors: u64,
    room: usize,
    id: Option<Id128>,
    partitions: Vec<FdiskPartition>,
}

/// One of the two libraries, with a device. Errors are errno numbers.
pub trait Side<'a>: Sized {
    type Library;
    fn open(
        lib: &'a Self::Library,
        fd: BorrowedFd<'_>,
        is_read_only: bool,
        sector_size: u32,
    ) -> Result<Self, i32>;
    fn state(&self) -> State;
    fn partitions(&self) -> Vec<FdiskPartition>;
    fn create(&mut self) -> Result<(), i32>;
    fn set_id(&mut self, id: Id128) -> Result<(), i32>;
    fn add(&mut self, pa: &FdiskPartition) -> Result<usize, i32>;
    fn set(&mut self, partno: usize, pa: &FdiskPartition) -> Result<(), i32>;
    fn delete(&mut self, partno: usize) -> Result<(), i32>;
    fn write(&mut self) -> Result<(), i32>;
}

struct Ours(FdiskContext);

fn check<T>(r: sd_basic::Result<T>) -> Result<T, i32> {
    r.map_err(|e| e as i32)
}

impl<'a> Side<'a> for Ours {
    type Library = ();

    fn open(
        (): &'a (),
        fd: BorrowedFd<'_>,
        is_read_only: bool,
        sector_size: u32,
    ) -> Result<Self, i32> {
        check(FdiskContext::from_fd(fd, "disk", is_read_only, sector_size)).map(Self)
    }

    fn state(&self) -> State {
        let c = &self.0;
        State {
            has_label: c.has_label(),
            is_gpt: c.is_gpt(),
            sector_size: c.sector_size(),
            grain: c.grain_size(),
            first_lba: c.first_lba(),
            last_lba: c.last_lba(),
            sectors: c.sectors(),
            room: c.max_partitions(),
            id: c.disk_id().ok(),
            partitions: if c.is_gpt() {
                self.partitions()
            } else {
                Vec::new()
            },
        }
    }

    fn partitions(&self) -> Vec<FdiskPartition> {
        self.0.partitions().unwrap()
    }

    fn create(&mut self) -> Result<(), i32> {
        check(self.0.create_gpt())
    }

    fn set_id(&mut self, id: Id128) -> Result<(), i32> {
        check(self.0.set_disk_id(id))
    }

    fn add(&mut self, pa: &FdiskPartition) -> Result<usize, i32> {
        check(self.0.add_partition(pa))
    }

    fn set(&mut self, partno: usize, pa: &FdiskPartition) -> Result<(), i32> {
        check(self.0.set_partition(partno, pa))
    }

    fn delete(&mut self, partno: usize) -> Result<(), i32> {
        check(self.0.delete_partition(partno))
    }

    fn write(&mut self) -> Result<(), i32> {
        check(self.0.write())
    }
}

#[derive(Clone, Debug)]
enum Step {
    /// Opens the device, again if it is open.
    Open {
        is_read_only: bool,
        sector_size: u32,
    },
    Resize(u64),
    /// With an ID, since a new one is random.
    Create(Id128),
    SetId(Id128),
    Add(FdiskPartition),
    Set(usize, FdiskPartition),
    Delete(usize),
    /// Puts the same partitions into a new table, as homed does it.
    Recreate(Id128),
    Write,
}

fn has_grown(fd: BorrowedFd<'_>, state: &State) -> bool {
    let st = nix::sys::stat::fstat(fd).unwrap();
    st.st_size as u64 / state.sector_size > state.sectors
}

fn is_complete(pa: &FdiskPartition, partno: Option<usize>) -> bool {
    let has_number = pa.partno_follow_default || partno.is_some();
    pa.start.is_some() && pa.size.is_some() && has_number
}

/// Every result as text, each with the number of its step
fn play<'a, S: Side<'a>>(lib: &'a S::Library, fd: BorrowedFd<'_>, steps: &[Step]) -> Vec<String> {
    let mut side: Option<S> = None;
    let mut log = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let mut say = |x: &dyn Debug| log.push(format!("{i} {x:?}"));
        match step {
            Step::Open {
                is_read_only,
                sector_size,
            } => {
                side = None;
                match S::open(lib, fd, *is_read_only, *sector_size) {
                    Ok(s) => side = Some(s),
                    Err(e) => say(&("open", e)),
                }
            }
            Step::Resize(size) => {
                side = None;
                nix::unistd::ftruncate(fd, *size as i64).unwrap();
            }
            _ => {}
        }
        let Some(s) = &mut side else {
            say(&());
            continue;
        };
        // Writing can make a file larger. After that libfdisk puts a wrong position into the backup of a new table.
        let is_new = matches!(step, Step::Create(_) | Step::Recreate(_));
        if is_new && has_grown(fd, &s.state()) {
            continue;
        }
        match step {
            Step::Open { .. } | Step::Resize(_) => {}
            Step::Create(id) => {
                let r = s.create();
                say(&r);
                if r.is_err() {
                    // libfdisk crashes with whatever comes next.
                    side = None;
                    continue;
                }
                say(&s.set_id(*id));
            }
            Step::SetId(id) => {
                if s.state().is_gpt {
                    say(&s.set_id(*id));
                }
            }
            _ if !s.state().is_gpt => {}
            // libfdisk asks a user for what is missing, whom neither has, and fails in some way.
            Step::Add(pa) if !is_complete(pa, pa.partno) => say(&s.add(pa).is_err()),
            Step::Add(pa) => say(&s.add(pa)),
            Step::Set(partno, pa) => {
                let is_there = s.partitions().iter().any(|p| p.partno == Some(*partno));
                let r = s.set(*partno, pa);
                if is_there || is_complete(pa, Some(*partno)) {
                    say(&r);
                } else {
                    say(&r.is_err());
                }
            }
            Step::Delete(partno) => say(&s.delete(*partno)),
            Step::Recreate(id) => {
                let partitions = s.partitions();
                say(&s.create());
                say(&s.set_id(*id));
                for pa in partitions.iter().filter(|pa| is_complete(pa, pa.partno)) {
                    say(&s.add(pa));
                }
            }
            Step::Write => {}
        }
        // libfdisk corrects some values of the tables of SGI and Sun on that occasion.
        let mut start = [0; 512];
        let _ = nix::sys::uio::pread(fd, &mut start, 0);
        let is_corrected =
            start.starts_with(b"\x0b\xe5\xa9\x41") || start[508..510] == *b"\xda\xbe";
        let state = s.state();
        // On a disk that is tiny now, nothing is left between the two copies, or they overlap. Ours refuses that.
        let is_too_small = state.is_gpt && state.last_lba < state.first_lba;
        if matches!(step, Step::Write) && state.has_label && !is_corrected && !is_too_small {
            say(&s.write());
        }
        let mut state = s.state();
        if state.has_label && !state.is_gpt {
            // Of the other tables we only know that they are there.
            (state.first_lba, state.last_lba, state.grain, state.room) = (0, 0, 0, 0);
        }
        say(&state);
    }
    log
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        // SplitMix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len() as u64) as usize]
    }

    fn maybe<T>(&mut self, make: impl FnOnce(&mut Self) -> T) -> Option<T> {
        (!self.one_in(4)).then(|| make(self))
    }

    fn id(&mut self) -> Id128 {
        const KNOWN: [&str; 4] = [
            "c12a7328f81f11d2ba4b00a0c93ec93b",
            "0fc63daf848347728e793d69d8477de4",
            "773f91ef66d449b5bd83d683bf40ad16",
            "00000000000000000000000000000000",
        ];
        if self.one_in(3) {
            return KNOWN[self.below(4) as usize].parse().unwrap();
        }
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&self.next().to_le_bytes());
        bytes[8..].copy_from_slice(&self.next().to_le_bytes());
        Id128::from_bytes(bytes)
    }

    /// Mostly where something can be, sometimes just any number
    fn sector(&mut self, sectors: u64) -> u64 {
        match self.below(12) {
            0 => self.next(),
            1 => self.next() >> self.below(64),
            2 => u64::MAX - self.below(3),
            3 => self.below(4),
            4 => sectors.saturating_sub(self.below(80)),
            5 => self.below(sectors),
            6 | 7 => 34 + self.below(20),
            _ => self.below(sectors / 8 + 1) * 8,
        }
    }

    fn name(&mut self) -> Vec<u8> {
        const PIECES: [&str; 8] = [
            "a",
            "root",
            " ",
            "\u{e9}",
            "\u{20ac}",
            "\u{1f600}",
            "\u{7ff}\u{800}",
            "_empty",
        ];
        let n = self.pick(&[0, 1, 2, 5, 40]);
        let mut name: Vec<u8> = (0..n)
            .flat_map(|_| self.pick(&PIECES).as_bytes().to_vec())
            .collect();
        if self.one_in(4) {
            name.push(self.pick(&[0x80, 0xc3, 0xed, 0xe2, 0xff]));
        }
        name
    }

    fn attrs(&mut self) -> String {
        const WORDS: [&str; 15] = [
            "48",
            "60",
            "63",
            "GUID:59",
            "59",
            "RequiredPartition",
            concat!("RequiredParti", "ton"),
            "0x3c",
            "077",
            "08",
            "GUID:0x",
            "NoBlockIOProtocol",
            "LegacyBIOSBootable",
            "0",
            "nonsense",
        ];
        let n = self.pick(&[0, 1, 1, 2, 3]);
        let words: Vec<_> = (0..n).map(|_| self.pick(&WORDS[..])).collect();
        words.join(self.pick(&[",", " ", ", "]))
    }

    fn partition(&mut self, sectors: u64) -> FdiskPartition {
        FdiskPartition {
            partno: self.maybe(|r| r.pick(&[0, 1, 2, 3, 4, 5, 6, 127, 128, 500]) as usize),
            start: self.maybe(|r| r.sector(sectors)).filter(|n| *n != u64::MAX),
            size: self.maybe(|r| r.sector(sectors)).filter(|n| *n != u64::MAX),
            type_: self.maybe(Self::id),
            uuid: Some(self.id()),
            name: self.maybe(Self::name),
            attrs: self.maybe(Self::attrs),
            size_explicit: self.one_in(2),
            partno_follow_default: self.one_in(3),
        }
    }

    /// In bytes. Below 2^20 there may be no space for a table at all.
    fn size(&mut self) -> u64 {
        match self.below(8) {
            0 => self.below(100 << 10),
            1 => (5 << 40) + (self.below(1 << 30) << 9),
            2 => (2 << 40) + self.pick(&[0, 512, 4096, 1 << 20]),
            3 => 8193 * self.pick(&[512, 1024, 2048, 4096]),
            _ => self.below(20 << 20),
        }
    }

    fn steps(&mut self, mut size: u64, sector_sizes: &[u32], can_resize: bool) -> Vec<Step> {
        let mut sector_size = self.pick(sector_sizes);
        let open = |r: &mut Self, sector_size| Step::Open {
            is_read_only: r.one_in(12),
            sector_size,
        };
        let mut steps = vec![open(self, sector_size), Step::Create(self.id())];
        for _ in 0..self.below(40) {
            let sectors = size / u64::from(sector_size.max(512));
            let partno = self.pick(&[0, 1, 2, 3, 4, 5, 6, 127, 200]) as usize;
            let step = match self.below(24) {
                0 if can_resize => {
                    size = match self.below(3) {
                        0 => self.size(),
                        1 => size + self.below(3) * 512,
                        _ => size.saturating_sub(self.below(3) * 512),
                    };
                    steps.push(Step::Resize(size));
                    open(self, sector_size)
                }
                1 => {
                    if self.one_in(4) {
                        sector_size = self.pick(sector_sizes);
                    }
                    open(self, sector_size)
                }
                2 if self.one_in(4) => Step::Create(self.id()),
                3 => Step::SetId(self.id()),
                4 => Step::Recreate(self.id()),
                5..=7 => Step::Delete(partno),
                8..=10 => Step::Write,
                11..=16 => Step::Set(partno, self.partition(sectors)),
                _ => Step::Add(self.partition(sectors)),
            };
            steps.push(step);
        }
        steps.push(Step::Write);
        steps.push(open(self, sector_size));
        steps
    }
}

/// The blocks that are not empty
fn contents(file: &File) -> BTreeMap<u64, Vec<u8>> {
    const BLOCK: u64 = 4096;
    let mut blocks = BTreeMap::new();
    let mut at = 0i64;
    // SAFETY: the call has no pointers.
    let seek = |at, whence| unsafe { libc::lseek(file.as_raw_fd(), at, whence) };
    loop {
        let start = seek(at, libc::SEEK_DATA);
        if start < 0 {
            return blocks;
        }
        at = seek(start, libc::SEEK_HOLE);
        for block in start as u64 / BLOCK..(at as u64).div_ceil(BLOCK) {
            let mut data = vec![0; BLOCK as usize];
            let n = file.read_at(&mut data, block * BLOCK).unwrap();
            data.truncate(n);
            if data.iter().any(|b| *b != 0) {
                blocks.insert(block, data);
            }
        }
    }
}

/// With both values. For the size it is the end of the shorter one.
fn first_different_byte(a: &File, b: &File) -> Option<(u64, u8, u8)> {
    let (old, new) = (contents(a), contents(b));
    for block in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
        let byte = |of: &BTreeMap<u64, Vec<u8>>, i| {
            of.get(block)
                .and_then(|data| data.get(i).copied())
                .unwrap_or(0)
        };
        for i in 0..4096 {
            if byte(&old, i) != byte(&new, i) {
                return Some((block * 4096 + i as u64, byte(&old, i), byte(&new, i)));
            }
        }
    }
    let [a, b] = [a, b].map(|file| file.metadata().unwrap().len());
    (a != b).then_some((a.min(b), 0, 0))
}

fn copy(file: &File) -> File {
    let new = File::from(memfd_new(Some("copy")).unwrap());
    new.set_len(file.metadata().unwrap().len()).unwrap();
    for (block, data) in contents(file) {
        new.write_all_at(&data, block * 4096).unwrap();
    }
    new
}

fn number(variable: &str, default: u64) -> u64 {
    std::env::var(variable).map_or(default, |n| n.parse().unwrap())
}

#[derive(Debug, Default)]
struct Counts {
    images: u64,
    steps: usize,
    done: usize,
    refused: usize,
    partitions: usize,
    /// How often libfdisk crashed or did not end, by the signal
    crashed: BTreeMap<&'static str, u64>,
    different: u64,
}

impl Counts {
    fn add(&mut self, steps: &[Step], log: &[String]) {
        self.images += 1;
        self.steps += steps.len();
        self.done += log.iter().filter(|l| l.contains(" Ok")).count();
        self.refused += log.iter().filter(|l| l.contains(" Err")).count();
        let last = log.iter().rev().find(|l| l.contains(" State"));
        self.partitions += last.map_or(0, |l| l.matches("FdiskPartition").count());
    }
}

fn show_first_difference(steps: &[Step], theirs: &[String], ours: &[String]) {
    let same = theirs.iter().zip(ours).take_while(|(a, b)| a == b).count();
    let line = |log: &[String], i: usize| log.get(i).cloned().unwrap_or_default();
    let step = line(ours, same);
    let step = step.split(' ').next().and_then(|n| n.parse::<usize>().ok());
    for (i, step) in steps
        .iter()
        .enumerate()
        .take(step.map_or(usize::MAX, |n| n + 1))
    {
        println!("  {i}: {step:?}");
    }
    if let Some(before) = same.checked_sub(1) {
        println!("  before: {}", line(ours, before));
    }
    println!("  C:      {}", line(theirs, same));
    println!("  ours:   {}", line(ours, same));
}

/// Runs libfdisk in a process of its own, since damaged tables make it crash or loop. The error is the signal that ended it.
fn play_theirs(lib: &LibFdisk, disk: &File, steps: &[Step]) -> Result<Vec<String>, i32> {
    let mut pipe = [0; 2];
    // SAFETY: the array has space for the two descriptors.
    assert_eq!(
        unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) },
        0
    );
    // SAFETY: the call above made them.
    let [read, write] = pipe.map(|fd| File::from(unsafe { OwnedFd::from_raw_fd(fd) }));
    // SAFETY: the child only does what the parent did as well, and glibc allows it to allocate memory.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        // Its assertions would fill the journal with core dumps.
        let none = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: the pointer is valid.
        unsafe { libc::setrlimit(libc::RLIMIT_CORE, &raw const none) };
        // SAFETY: no pointers.
        unsafe { libc::alarm(3) };
        let log = play::<Theirs<'_>>(lib, disk.as_fd(), steps).join("\n");
        let is_sent = std::io::Write::write_all(&mut &write, log.as_bytes()).is_ok();
        // SAFETY: ends the child without what the parent has registered.
        unsafe { libc::_exit((!is_sent).into()) }
    }
    drop(write);
    let log = std::io::read_to_string(&read).unwrap();
    let mut status = 0;
    // SAFETY: the pointer is valid.
    unsafe { libc::waitpid(pid, &raw mut status, 0) };
    if libc::WIFSIGNALED(status) {
        return Err(libc::WTERMSIG(status));
    }
    assert_eq!(status, 0);
    Ok(log.lines().map(str::to_owned).collect())
}

fn compare(lib: &LibFdisk, disk: &File, steps: &[Step], counts: &mut Counts) {
    let (their_disk, our_disk) = (copy(disk), copy(disk));
    let ours = play::<Ours>(&(), our_disk.as_fd(), steps);
    counts.add(steps, &ours);
    let theirs = match play_theirs(lib, &their_disk, steps) {
        Ok(theirs) => theirs,
        Err(signal) => {
            let signal = nix::sys::signal::Signal::try_from(signal).unwrap().as_str();
            *counts.crashed.entry(signal).or_default() += 1;
            return;
        }
    };
    let difference = first_different_byte(&their_disk, &our_disk);
    if theirs == ours && difference.is_none() {
        return;
    }
    counts.different += 1;
    if counts.different <= number("SHOW", 3) {
        println!(
            "=== disk {} of {} bytes, first different byte: {difference:?}",
            counts.images,
            disk.metadata().unwrap().len(),
        );
        show_first_difference(steps, &theirs, &ours);
        if let Some((at, ..)) = difference {
            for (name, disk) in [("before", disk), ("C", &their_disk), ("ours", &our_disk)] {
                let mut sector = [0; 128];
                let _ = disk.read_at(&mut sector, at / 512 * 512);
                println!("  {name}: {sector:x?}");
            }
        }
    }
}

fn finish(counts: &Counts) {
    println!("{counts:?}");
    assert_eq!(counts.different, 0);
}

const SECTOR_SIZES: [u32; 5] = [0, 512, 1024, 2048, 4096];

#[test]
#[ignore = "needs $LIBFDISK"]
fn same_tables_after_random_steps() {
    let lib = LibFdisk::load();
    let mut random = Random(number("SEED", 1));
    let mut counts = Counts::default();
    for _ in 0..number("ROUNDS", 1000) {
        let disk = File::from(memfd_new(Some("disk")).unwrap());
        let size = random.size();
        disk.set_len(size).unwrap();
        if random.one_in(3) && size > 2048 {
            // Something else that is there already
            let at = random.pick(&[0, 508, 510, 512, 512 + 132]);
            let magic = random.pick(&[
                b"\x0b\xe5\xa9\x41",
                b"\x55\xaa\x55\xaa",
                b"\xda\xbe\x55\xaa",
                b"\xc9\xc2\xd4\xc1",
                b"\x57\x45\x56\x82",
            ]);
            disk.write_all_at(magic, at).unwrap();
            disk.write_all_at(&random.next().to_le_bytes(), 600)
                .unwrap();
        }
        let mut steps = random.steps(size, &SECTOR_SIZES, true);
        if random.one_in(4) {
            steps.remove(1);
        }
        compare(&lib, &disk, &steps, &mut counts);
    }
    finish(&counts);
}

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |c, b| {
        (0..8).fold(c ^ u32::from(*b), |c, _| {
            c >> 1 ^ if c & 1 == 0 { 0 } else { 0xedb8_8320 }
        })
    })
}

/// A header on a disk, changed in place
struct Header<'a> {
    disk: &'a File,
    at: u64,
    sector: [u8; 512],
}

impl<'a> Header<'a> {
    fn new(disk: &'a File, at: u64) -> Option<Self> {
        let mut sector = [0; 512];
        disk.read_exact_at(&mut sector, at).ok()?;
        sector
            .starts_with(b"EFI PART")
            .then_some(Self { disk, at, sector })
    }

    fn u32(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.sector[at..at + 4].try_into().unwrap())
    }

    fn u64(&self, at: usize) -> u64 {
        u64::from_le_bytes(self.sector[at..at + 8].try_into().unwrap())
    }

    fn write(&mut self, has_valid_checksums: bool, entries: &[u8]) {
        if has_valid_checksums {
            self.sector[88..92].copy_from_slice(&crc32(entries).to_le_bytes());
            self.sector[16..20].fill(0);
            let size = (self.u32(12) as usize).min(512);
            let crc = crc32(&self.sector[..size]);
            self.sector[16..20].copy_from_slice(&crc.to_le_bytes());
        }
        self.disk.write_all_at(&self.sector, self.at).unwrap();
    }
}

/// Numbers around those that mean something
fn odd_number(random: &mut Random, old: u64, sectors: u64) -> u64 {
    match random.below(8) {
        0 => old.wrapping_add(1),
        1 => old.wrapping_sub(1),
        2 => random.below(4),
        3 => u64::MAX - random.below(3),
        4 => (sectors + 2).saturating_sub(random.below(5)),
        5 => sectors.saturating_sub(random.below(40)),
        6 => random.next() >> random.below(64),
        _ => random.below(sectors),
    }
}

fn damage(random: &mut Random, disk: &File, sector_size: u64) {
    let size = disk.metadata().unwrap().len();
    let sectors = size / sector_size;
    for _ in 0..random.pick(&[1, 1, 2, 3]) {
        if random.one_in(6) {
            // Of the MBR, most of all the types of its partitions and its signature
            let at = match random.below(3) {
                0 => 450 + 16 * random.below(4),
                1 => 510 + random.below(2),
                _ => random.below(512),
            };
            let value = random.pick(&[0, 0, 0xee, 0x83, 0xff]);
            disk.write_all_at(&[value], at).unwrap();
            continue;
        }
        let at = if random.one_in(2) { 1 } else { sectors - 1 } * sector_size;
        let Some(mut header) = Header::new(disk, at) else {
            continue;
        };
        let is_valid = !random.one_in(4);
        let array = header.u64(72).wrapping_mul(sector_size);
        let array_size = u64::from(header.u32(80)) * u64::from(header.u32(84));
        if array_size > 1 << 20 || array > size {
            continue;
        }
        let mut entries = vec![0; array_size as usize];
        if disk.read_exact_at(&mut entries, array).is_err() {
            continue;
        }
        if random.one_in(2) {
            let field = 24 + 8 * random.below(8) as usize;
            if random.one_in(6) {
                header.sector[random.below(512) as usize] = random.next() as u8;
            } else if field == 80 && !random.one_in(4) {
                // Number and size of the entries
                let value = random.pick(&[0, 1, 4, 127, 129, 1 << 15, 1 << 31]) as u32;
                let field = random.pick(&[80, 84]);
                header.sector[field..field + 4].copy_from_slice(&value.to_le_bytes());
            } else {
                let value = odd_number(random, header.u64(field), sectors);
                header.sector[field..field + 8].copy_from_slice(&value.to_le_bytes());
            }
        } else {
            for _ in 0..random.pick(&[1, 1, 2, 5]) {
                let i = random.pick(&[0, 1, 2, 3, 127]) as usize * header.u32(84) as usize;
                let Some(entry) = entries.get_mut(i..i + 128) else {
                    continue;
                };
                let field = 8 * random.below(16) as usize;
                let old = u64::from_le_bytes(entry[field..field + 8].try_into().unwrap());
                let field = if random.one_in(2) {
                    random.pick(&[32, 40])
                } else {
                    field
                };
                let value = odd_number(random, old, sectors);
                entry[field..field + 8].copy_from_slice(&value.to_le_bytes());
                if random.one_in(2) {
                    entry[0] |= 1;
                }
            }
            disk.write_all_at(&entries, array).unwrap();
        }
        header.write(is_valid, &entries);
    }
}

/// Whether ours is meant to do something else than libfdisk with it.
fn is_known(disk: &File, sector_size: u64) -> bool {
    let sectors = disk.metadata().unwrap().len() / sector_size;
    let primary = Header::new(disk, sector_size);
    let end = primary.as_ref().map_or(0, |h| h.u64(32));
    let backups = [end, sectors - 1].map(|lba| Header::new(disk, lba.checked_mul(sector_size)?));
    let array = |h: &Header<'_>| {
        let size = u64::from(h.u32(80)) * u64::from(h.u32(84));
        h.u64(72)..h.u64(72).saturating_add(size.div_ceil(sector_size))
    };
    // Where libfdisk multiplies with the size of a sector, and goes on with the low 64 bits.
    let is_too_large = |h: &Header<'_>| {
        [32, 72]
            .iter()
            .any(|at| h.u64(*at) > i64::MAX as u64 / sector_size)
    };
    let headers = primary.iter().chain(backups.iter().flatten());
    headers.into_iter().any(is_too_large)
        || backups.iter().flatten().any(|backup| {
            // Where the primary one is, or would be
            let used = primary.as_ref().map_or(2..34, array);
            let array = array(backup);
            array.contains(&1)
                || used.contains(&array.start)
                || array.contains(&used.start)
                || [&used, &array]
                    .iter()
                    .any(|a| a.contains(&(backup.at / sector_size)))
                || backup.u64(32) != 1
                || primary
                    .as_ref()
                    .is_some_and(|h| h.sector[80..88] != backup.sector[80..88])
        })
}

/// Tables that others have made
fn images() -> Vec<File> {
    let mut images = Vec::new();
    for directory in std::env::var("FDISK_IMAGES").unwrap_or_default().split(':') {
        for entry in std::fs::read_dir(directory).into_iter().flatten() {
            images.push(File::open(entry.unwrap().path()).unwrap());
        }
    }
    images
}

#[test]
#[ignore = "needs $LIBFDISK"]
fn same_tables_after_damage() {
    let lib = LibFdisk::load();
    let mut random = Random(number("SEED", 2));
    let mut counts = Counts::default();
    let mut known = 0;
    for image in images() {
        for sector_size in SECTOR_SIZES {
            let steps = [
                Step::Open {
                    is_read_only: false,
                    sector_size,
                },
                Step::Write,
                Step::Open {
                    is_read_only: true,
                    sector_size,
                },
            ];
            compare(&lib, &image, &steps, &mut counts);
        }
    }
    println!("{counts:?} for images of others");
    for _ in 0..number("ROUNDS", 2000) {
        let disk = File::from(memfd_new(Some("disk")).unwrap());
        let size = random.size().max(1 << 18);
        disk.set_len(size).unwrap();
        let sector_size = random.pick(&SECTOR_SIZES[1..]);
        let steps: Vec<_> = random
            .steps(size, &[sector_size], false)
            .into_iter()
            .filter(|step| {
                !matches!(
                    step,
                    Step::Open {
                        is_read_only: true,
                        ..
                    }
                )
            })
            .collect();
        play::<Ours>(&(), disk.as_fd(), &steps);
        damage(&mut random, &disk, sector_size.into());
        if is_known(&disk, sector_size.into()) {
            known += 1;
            continue;
        }
        if random.one_in(8) {
            disk.set_len(size - random.below(4) * u64::from(sector_size))
                .unwrap();
        }
        let can_resize = random.one_in(4);
        let mut steps = random.steps(size, &[sector_size], can_resize);
        if !random.one_in(8) {
            steps.remove(1);
        }
        if random.one_in(2) {
            steps.truncate(3);
            steps.insert(1, Step::Write);
        }
        compare(&lib, &disk, &steps, &mut counts);
    }
    println!("{known} left out, in which ours does something else");
    finish(&counts);
}

#[test]
#[ignore = "needs $LIBFDISK"]
fn same_names() {
    let lib = LibFdisk::load();
    for dev in [
        "/dev/sda",
        "/dev/nvme0n1",
        "/dev/loop7",
        "/dev/disk/by-id/x",
        "/dev/disk/by-id/x1",
        "/dev/disk/by-path/x",
        "/dev/mapper/x",
        "/dev/mapper/x1",
        "/dev/mapperx",
        "/dev/discs/disc0/disc",
        "disc",
        "/dev/dm-",
        "/dev/dm-x",
        "/dev/dm-99999",
        "image",
        "",
        "1",
        "/",
        "/proc/self/fd/3",
        "\u{e9}",
    ] {
        for partno in [0, 1, 10, usize::MAX >> 1] {
            assert_eq!(
                fdisk_partname(dev, partno),
                lib.partname(dev, partno),
                "{dev}"
            );
        }
    }
}

/// Overwrites the devices. Theirs have a topology, which plain files do not.
#[test]
#[ignore = "needs $LIBFDISK and $FDISK_DEVICES"]
fn same_tables_on_devices() {
    let Ok(devices) = std::env::var("FDISK_DEVICES") else {
        println!("no devices, skipping without $FDISK_DEVICES");
        return;
    };
    let lib = LibFdisk::load();
    let mut random = Random(number("SEED", 3));
    let mut counts = Counts::default();
    for device in devices.split(':') {
        let open = || File::options().read(true).write(true).open(device).unwrap();
        let size = std::io::Seek::seek(&mut open(), std::io::SeekFrom::End(0)).unwrap();
        let clear = || open().write_all_at(&vec![0; size as usize], 0).unwrap();
        let read = || {
            let mut data = vec![0; size as usize];
            open().read_exact_at(&mut data, 0).unwrap();
            data
        };
        for _ in 0..number("ROUNDS", 100) {
            let steps = random.steps(size, &SECTOR_SIZES, false);
            clear();
            let theirs = play_theirs(&lib, &open(), &steps).unwrap();
            let their_data = read();
            clear();
            let ours = play::<Ours>(&(), open().as_fd(), &steps);
            counts.add(&steps, &ours);
            let is_same_data = their_data == read();
            if theirs != ours || !is_same_data {
                counts.different += 1;
                println!("=== {device}, same data: {is_same_data}");
                show_first_difference(&steps, &theirs, &ours);
            }
        }
        let c = FdiskContext::open(device, true, 0).unwrap();
        println!(
            "{device}: {} sectors of {}, grain {}, first {}",
            c.sectors(),
            c.sector_size(),
            c.grain_size(),
            c.first_lba()
        );
    }
    finish(&counts);
}
