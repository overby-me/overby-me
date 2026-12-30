//! Functions of libblkid over our prober, for the programs of util-linux and its own tests: see `tests/upstream.rs`. Never installed. What systemd does not
//! use is not here, so that a program ends when it wants it: the cache of all devices, and lists of all names that are known.
//!
//! With `$SD_BLKID_BROKEN` the program ends as soon as it needs us. Tests that pass nevertheless say nothing about us.

#![allow(clippy::missing_safety_doc)]

use std::ffi::{CStr, CString, OsStr, c_char, c_int, c_uint, c_ulong, c_ulonglong};
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::ptr::{null, null_mut};

use sd_basic::{Errno, Result};
use sd_blkid::{
    Filter, Hints, PartitionFlags, PartitionList, Probe, SuperblockFlags, Topology, Usage,
    encode_string, safe_string,
};

const FLTR_NOTIN: c_int = 1;
const PROBE_OK: c_int = 0;
const PROBE_NONE: c_int = 1;
const PROBE_ERROR: c_int = -1;
const PROBE_AMBIGUOUS: c_int = -2;

/// Values that are no text, and so have no NUL byte at the end
const RAW: [&str; 5] = [
    "SBMAGIC",
    "PTMAGIC",
    "LABEL_RAW",
    "UUID_RAW",
    "UUID_SUB_RAW",
];

struct Value {
    name: CString,
    data: Vec<u8>,
    len: usize,
}

pub struct Table {
    kind: CString,
    id: Option<CString>,
    offset: u64,
}

pub struct Partition {
    list: *const List,
    index: usize,
    uuid: Option<CString>,
    name: Option<CString>,
    type_string: Option<CString>,
}

pub struct List {
    ours: PartitionList,
    tables: Vec<Table>,
    partitions: Vec<Partition>,
}

/// Ours is made with the device, but in C the device can come at any time, so what is set before is kept.
type Setting = Box<dyn Fn(&mut Probe<'static>)>;

#[derive(Default)]
pub struct Pr {
    ours: Option<Probe<'static>>,
    device: Option<(RawFd, u64, u64)>,
    path: Option<OwnedFd>,
    hints: Vec<String>,
    settings: Vec<Setting>,
    values: Vec<Value>,
    list: Option<Box<List>>,
    topology: Option<Box<Topology>>,
    /// blkid_probe_hide_range() has done both, as ours has one function for them.
    is_back: bool,
}

fn failed(e: Errno) -> c_int {
    // SAFETY: always sound.
    unsafe { *libc::__errno_location() = e as c_int };
    PROBE_ERROR
}

/// Not by abort(), whose core dumps go to the journal of the machine.
fn unsupported(what: &str) -> ! {
    eprintln!("sd-blkid: {what}");
    // SAFETY: always sound.
    unsafe { libc::_exit(134) }
}

/// A panic says where it was and ends the program, without a core dump for the journal of the machine.
fn install_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            eprintln!("sd-blkid: {info}");
            // SAFETY: always sound.
            unsafe { libc::_exit(134) }
        }));
    });
}

fn text(s: impl Into<Vec<u8>>) -> CString {
    let mut s = s.into();
    s.truncate(s.iter().position(|b| *b == 0).unwrap_or(s.len()));
    CString::new(s).unwrap()
}

fn pointer(s: Option<&CString>) -> *const c_char {
    s.map_or(null(), |s| s.as_ptr())
}

impl Pr {
    fn new() -> *mut Self {
        if std::env::var_os("SD_BLKID_BROKEN").is_some() {
            unsupported("not there");
        }
        install_hook();
        Box::into_raw(Box::default())
    }

    fn set(&mut self, setting: impl Fn(&mut Probe<'static>) + 'static) -> c_int {
        if let Some(pr) = &mut self.ours {
            setting(pr);
        }
        self.settings.push(Box::new(setting));
        0
    }

    fn open(&mut self) -> Result {
        let Some((fd, offset, size)) = self.device else {
            return Ok(());
        };
        let mut hints = Hints::default();
        for hint in &self.hints {
            hints.add(hint)?;
        }
        // SAFETY: the caller keeps it open, as in C.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let mut pr = Probe::with_hints(fd, offset, size, hints)?;
        for setting in &self.settings {
            setting(&mut pr);
        }
        self.ours = Some(pr);
        Ok(())
    }

    fn run(&mut self, f: impl FnOnce(&mut Probe<'static>) -> Result<bool>) -> c_int {
        let Some(pr) = &mut self.ours else {
            return failed(Errno::EINVAL);
        };
        let r = f(pr);
        self.is_back = false;
        self.values = pr
            .values()
            .map(|(name, data)| {
                let mut data = data.to_vec();
                if !RAW.contains(&name) && !data.ends_with(b"\0") {
                    data.push(0);
                }
                let len = data.len();
                // For those who do not look at the length
                data.push(0);
                Value {
                    name: text(name),
                    data,
                    len,
                }
            })
            .collect();
        match r {
            Ok(true) => PROBE_OK,
            Ok(false) => PROBE_NONE,
            Err(Errno::EUCLEAN) => PROBE_AMBIGUOUS,
            Err(e) => failed(e),
        }
    }

    unsafe fn give(value: Option<&Value>, data: *mut *const c_char, len: *mut usize) -> c_int {
        let Some(value) = value else {
            return PROBE_ERROR;
        };
        // SAFETY: variables of the caller.
        unsafe {
            if !data.is_null() {
                *data = value.data.as_ptr().cast();
            }
            if !len.is_null() {
                *len = value.len;
            }
        }
        0
    }
}

/// Names up to a NULL
unsafe fn names(list: *mut *mut c_char) -> Vec<String> {
    let mut names = Vec::new();
    // SAFETY: as promised by the caller.
    unsafe {
        while !(*list.add(names.len())).is_null() {
            let name = CStr::from_ptr(*list.add(names.len()));
            names.push(name.to_str().unwrap().to_owned());
        }
    }
    names
}

fn filter(flag: c_int) -> Filter {
    if flag == FLTR_NOTIN {
        Filter::NotIn
    } else {
        Filter::OnlyIn
    }
}

macro_rules! functions {
    ($($(#[$attribute:meta])* fn $name:ident($($arg:ident: $type:ty),*) $(-> $ret:ty)? $body:block)*) => {
        $(
            $(#[$attribute])*
            #[unsafe(no_mangle)]
            #[allow(unused_unsafe, clippy::undocumented_unsafe_blocks, reason = "each argument is as the header of the library wants it")]
            pub unsafe extern "C" fn $name($($arg: $type),*) $(-> $ret)? {
                unsafe { $body }
            }
        )*
    };
}

functions! {
    fn blkid_new_probe() -> *mut Pr {
        Pr::new()
    }

    fn blkid_new_probe_from_filename(path: *const c_char) -> *mut Pr {
        let path = OsStr::from_bytes(CStr::from_ptr(path).to_bytes());
        let pr = Pr::new();
        match Probe::from_path(path) {
            Ok(ours) => {
                (*pr).ours = Some(ours);
                (*pr).path = std::fs::File::open(path).ok().map(Into::into);
                pr
            }
            Err(e) => {
                blkid_free_probe(pr);
                failed(e);
                null_mut()
            }
        }
    }

    fn blkid_free_probe(pr: *mut Pr) {
        if !pr.is_null() {
            drop(Box::from_raw(pr));
        }
    }

    fn blkid_probe_set_device(pr: *mut Pr, fd: c_int, offset: i64, size: i64) -> c_int {
        (*pr).device = Some((fd, offset as u64, size as u64));
        (*pr).open().map_or_else(failed, |()| 0)
    }

    fn blkid_probe_set_hint(pr: *mut Pr, name: *const c_char, value: u64) -> c_int {
        let name = CStr::from_ptr(name).to_str().unwrap();
        let hint = if name.contains('=') { name.to_owned() } else { format!("{name}={value}") };
        if let Err(e) = Hints::default().add(&hint) {
            return failed(e);
        }
        (*pr).hints.push(hint);
        (*pr).open().map_or_else(failed, |()| 0)
    }

    fn blkid_probe_get_fd(pr: *mut Pr) -> c_int {
        let own = (*pr).path.as_ref().map(AsRawFd::as_raw_fd);
        own.or((*pr).device.map(|d| d.0)).unwrap_or(-1)
    }

    fn blkid_probe_get_size(pr: *mut Pr) -> i64 {
        (*pr).ours.as_ref().map_or(0, |pr| pr.size() as i64)
    }

    fn blkid_probe_get_sectorsize(pr: *mut Pr) -> c_uint {
        (*pr).ours.as_mut().map_or(512, Probe::sector_size)
    }

    fn blkid_probe_set_sectorsize(pr: *mut Pr, size: c_uint) -> c_int {
        (*pr).set(move |pr| pr.set_sector_size(size))
    }

    fn blkid_probe_is_wholedisk(pr: *mut Pr) -> c_int {
        (*pr).ours.as_mut().is_some_and(Probe::is_wholedisk).into()
    }

    fn blkid_probe_enable_superblocks(pr: *mut Pr, enable: c_int) -> c_int {
        (*pr).set(move |pr| pr.enable_superblocks(enable != 0))
    }

    fn blkid_probe_enable_topology(pr: *mut Pr, enable: c_int) -> c_int {
        (*pr).set(move |pr| pr.enable_topology(enable != 0))
    }

    fn blkid_probe_enable_partitions(pr: *mut Pr, enable: c_int) -> c_int {
        (*pr).set(move |pr| pr.enable_partitions(enable != 0))
    }

    fn blkid_probe_set_superblocks_flags(pr: *mut Pr, flags: c_int) -> c_int {
        let flags = SuperblockFlags::from_bits_retain(flags as u32);
        (*pr).set(move |pr| pr.set_superblock_flags(flags))
    }

    fn blkid_probe_set_partitions_flags(pr: *mut Pr, flags: c_int) -> c_int {
        let flags = PartitionFlags::from_bits_retain(flags as u32);
        (*pr).set(move |pr| pr.set_partition_flags(flags))
    }

    fn blkid_probe_filter_superblocks_type(pr: *mut Pr, flag: c_int, list: *mut *mut c_char) -> c_int {
        let names = names(list);
        (*pr).set(move |pr| {
            let names: Vec<_> = names.iter().map(String::as_str).collect();
            pr.filter_superblocks_type(filter(flag), &names);
        })
    }

    fn blkid_probe_filter_superblocks_usage(pr: *mut Pr, flag: c_int, usage: c_int) -> c_int {
        let usage = Usage::from_bits_retain(usage as u32);
        (*pr).set(move |pr| pr.filter_superblocks_usage(filter(flag), usage))
    }

    fn blkid_probe_filter_partitions_type(pr: *mut Pr, flag: c_int, list: *mut *mut c_char) -> c_int {
        let names = names(list);
        (*pr).set(move |pr| {
            let names: Vec<_> = names.iter().map(String::as_str).collect();
            pr.filter_partitions_type(filter(flag), &names);
        })
    }

    fn blkid_do_probe(pr: *mut Pr) -> c_int {
        (*pr).run(Probe::do_probe)
    }

    fn blkid_do_fullprobe(pr: *mut Pr) -> c_int {
        (*pr).run(Probe::do_fullprobe)
    }

    fn blkid_do_safeprobe(pr: *mut Pr) -> c_int {
        (*pr).run(Probe::do_safeprobe)
    }

    fn blkid_do_wipe(pr: *mut Pr, dry_run: c_int) -> c_int {
        let ours = (*pr).ours.as_mut().unwrap();
        ours.do_wipe(dry_run != 0).map_or_else(failed, |()| 0)
    }

    /// Ours only hides what it has just found, and then has another look.
    fn blkid_probe_hide_range(pr: *mut Pr, offset: u64, len: u64) -> c_int {
        let ours = (*pr).ours.as_mut().unwrap();
        let is_found = [["SBMAGIC", "SBMAGIC_OFFSET"], ["PTMAGIC", "PTMAGIC_OFFSET"]].iter().any(|[magic, at]| {
            ours.lookup_value(magic).is_some_and(|m| m.len() as u64 == len) && ours.lookup_u64(at) == Ok(offset)
        });
        if !is_found {
            unsupported("only hides what it has found");
        }
        (*pr).is_back = true;
        ours.do_wipe(true).map_or_else(failed, |()| 0)
    }

    fn blkid_probe_step_back(pr: *mut Pr) -> c_int {
        if !(*pr).is_back {
            unsupported("only steps back to hide something");
        }
        0
    }

    /// Ours leaves that to who uses it.
    fn blkid_wipe_all(pr: *mut Pr) -> c_int {
        blkid_probe_enable_superblocks(pr, 1);
        blkid_probe_set_superblocks_flags(pr, (SuperblockFlags::MAGIC | SuperblockFlags::BADCSUM).bits() as c_int);
        blkid_probe_enable_partitions(pr, 1);
        blkid_probe_set_partitions_flags(pr, (PartitionFlags::MAGIC | PartitionFlags::FORCE_GPT).bits() as c_int);
        while blkid_do_probe(pr) == PROBE_OK {
            blkid_do_wipe(pr, 0);
        }
        PROBE_OK
    }

    fn blkid_probe_numof_values(pr: *mut Pr) -> c_int {
        (*pr).values.len() as c_int
    }

    fn blkid_probe_get_value(pr: *mut Pr, n: c_int, name: *mut *const c_char, data: *mut *const c_char, len: *mut usize) -> c_int {
        let pr = &*pr;
        let value = pr.values.get(n as usize);
        if let Some(value) = value && !name.is_null() {
            *name = value.name.as_ptr();
        }
        Pr::give(value, data, len)
    }

    fn blkid_probe_lookup_value(pr: *mut Pr, name: *const c_char, data: *mut *const c_char, len: *mut usize) -> c_int {
        let (pr, name) = (&*pr, CStr::from_ptr(name));
        Pr::give(pr.values.iter().find(|v| v.name.as_c_str() == name), data, len)
    }

    fn blkid_probe_has_value(pr: *mut Pr, name: *const c_char) -> c_int {
        (blkid_probe_lookup_value(pr, name, null_mut(), null_mut()) == 0).into()
    }

    fn blkid_probe_get_topology(pr: *mut Pr) -> *const Topology {
        (*pr).topology = (*pr).ours.as_mut().and_then(Probe::topology).map(Box::new);
        (*pr).topology.as_deref().map_or(null(), |t| t)
    }

    fn blkid_topology_get_alignment_offset(t: *const Topology) -> c_ulong {
        (*t).alignment_offset
    }

    fn blkid_topology_get_minimum_io_size(t: *const Topology) -> c_ulong {
        (*t).minimum_io_size
    }

    fn blkid_topology_get_optimal_io_size(t: *const Topology) -> c_ulong {
        (*t).optimal_io_size
    }

    fn blkid_topology_get_logical_sector_size(t: *const Topology) -> c_ulong {
        (*t).logical_sector_size
    }

    fn blkid_topology_get_physical_sector_size(t: *const Topology) -> c_ulong {
        (*t).physical_sector_size
    }

    fn blkid_topology_get_dax(t: *const Topology) -> c_ulong {
        (*t).dax
    }

    fn blkid_topology_get_diskseq(t: *const Topology) -> c_ulonglong {
        (*t).diskseq
    }

    fn blkid_probe_get_partitions(pr: *mut Pr) -> *const List {
        let Some(ours) = &mut (*pr).ours else {
            return null();
        };
        let list = match ours.partitions() {
            Ok(Some(list)) => list,
            Ok(None) => return null(),
            Err(e) => {
                failed(e);
                return null();
            }
        };
        let tables = list.tables.iter().map(|t| Table {
            kind: text(t.kind),
            id: (!t.id.is_empty()).then(|| text(t.id.as_str())),
            offset: t.offset,
        });
        let tables = tables.collect();
        let mut list = Box::new(List { ours: list, tables, partitions: Vec::new() });
        let parent: *const List = &raw const *list;
        let partitions = list.ours.partitions.iter().enumerate().map(|(index, p)| Partition {
            list: parent,
            index,
            uuid: p.uuid_string().map(text),
            name: p.name().map(text),
            type_string: p.type_string().map(text),
        });
        list.partitions = partitions.collect();
        let list = (*pr).list.insert(list);
        &raw const **list
    }

    fn blkid_partlist_numof_partitions(list: *const List) -> c_int {
        (*list).partitions.len() as c_int
    }

    fn blkid_partlist_get_table(list: *const List) -> *const Table {
        let list = &*list;
        list.tables.first().map_or(null(), |t| t)
    }

    fn blkid_partlist_get_partition(list: *const List, n: c_int) -> *const Partition {
        let list = &*list;
        list.partitions.get(n as usize).map_or(null(), |p| p)
    }

    fn blkid_partlist_get_partition_by_partno(list: *const List, partno: c_int) -> *const Partition {
        let list = &*list;
        let is_it = |p: &&Partition| list.ours.partitions[p.index].partno == partno;
        list.partitions.iter().find(is_it).map_or(null(), |p| p)
    }

    fn blkid_partlist_devno_to_partition(list: *const List, devno: libc::dev_t) -> *const Partition {
        let list = &*list;
        let Some(p) = list.ours.by_devnum(devno) else {
            return null();
        };
        let index = list.ours.partitions.iter().position(|q| std::ptr::eq(p, q)).unwrap();
        &raw const list.partitions[index]
    }

    fn blkid_parttable_get_type(t: *const Table) -> *const c_char {
        (*t).kind.as_ptr()
    }

    fn blkid_parttable_get_id(t: *const Table) -> *const c_char {
        pointer((*t).id.as_ref())
    }

    fn blkid_parttable_get_offset(t: *const Table) -> i64 {
        (*t).offset as i64
    }

    fn blkid_partition_get_table(p: *const Partition) -> *const Table {
        let list = &*(*p).list;
        &raw const list.tables[ours(p).table]
    }

    fn blkid_partition_get_partno(p: *const Partition) -> c_int {
        ours(p).partno
    }

    fn blkid_partition_get_start(p: *const Partition) -> i64 {
        ours(p).start as i64
    }

    fn blkid_partition_get_size(p: *const Partition) -> i64 {
        ours(p).size as i64
    }

    fn blkid_partition_get_type(p: *const Partition) -> c_int {
        ours(p).kind
    }

    fn blkid_partition_get_flags(p: *const Partition) -> c_ulonglong {
        ours(p).flags
    }

    fn blkid_partition_get_type_string(p: *const Partition) -> *const c_char {
        pointer((*p).type_string.as_ref())
    }

    fn blkid_partition_get_uuid(p: *const Partition) -> *const c_char {
        pointer((*p).uuid.as_ref())
    }

    fn blkid_partition_get_name(p: *const Partition) -> *const c_char {
        pointer((*p).name.as_ref())
    }

    fn blkid_partition_is_extended(p: *const Partition) -> c_int {
        (*(*p).list).ours.is_extended(ours(p)).into()
    }

    /// systemd has its own.
    fn blkid_devno_to_wholedisk(devno: libc::dev_t, name: *mut c_char, _len: usize, disk: *mut libc::dev_t) -> c_int {
        match sd_basic::blockdev_util::block_get_whole_disk(devno) {
            Ok(d) if devno != 0 && name.is_null() => {
                *disk = d;
                0
            }
            _ => PROBE_ERROR,
        }
    }

    fn blkid_devno_to_devname(devno: libc::dev_t) -> *mut c_char {
        let path = format!("/sys/dev/block/{}:{}", libc::major(devno), libc::minor(devno));
        let Ok(target) = std::fs::read_link(path) else {
            return null_mut();
        };
        let name = text([b"/dev/", target.file_name().unwrap().as_bytes()].concat());
        libc::strdup(name.as_ptr())
    }

    fn blkid_encode_string(s: *const c_char, out: *mut c_char, size: usize) -> c_int {
        give_string(&encode_string(CStr::from_ptr(s).to_bytes(), size), out, size)
    }

    fn blkid_safe_string(s: *const c_char, out: *mut c_char, size: usize) -> c_int {
        give_string(&safe_string(CStr::from_ptr(s).to_bytes(), size), out, size)
    }
}

unsafe fn ours<'a>(p: *const Partition) -> &'a sd_blkid::Partition {
    // SAFETY: from a list of the caller, which has it as long as that.
    let (list, index) = unsafe { (&*(*p).list, (*p).index) };
    &list.ours.partitions[index]
}

unsafe fn give_string(s: &str, out: *mut c_char, size: usize) -> c_int {
    let s = text(s);
    let bytes = s.as_bytes_with_nul();
    if bytes.len() > size {
        return PROBE_ERROR;
    }
    // SAFETY: the caller has room for that much.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr().cast(), out, bytes.len()) };
    0
}
