//! Our tables as `unit-tests/libfdisk.c` wants them, which puts them into the libfdisk of util-linux for its own programs and tests: see
//! `tests/upstream.rs`. Never installed.

#![allow(clippy::missing_safety_doc)]

use std::ffi::{CStr, CString, c_char, c_int, c_uint};
use std::os::fd::BorrowedFd;
use std::ptr::null_mut;

use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::{Errno, Result};
use sd_fdisk::{FdiskContext, FdiskPartition};

#[repr(C)]
pub struct Partition {
    partno: i64,
    start: i64,
    size: i64,
    kind: *mut c_char,
    uuid: *mut c_char,
    name: *mut c_char,
    attrs: *mut c_char,
    size_explicit: c_int,
    partno_follow_default: c_int,
}

#[repr(C)]
pub struct Table {
    is_gpt: c_int,
    first_lba: u64,
    last_lba: u64,
    nents: u64,
    nparts: u64,
}

/// A panic says where it was and ends the program, without a core dump for the journal of the machine.
fn install_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            eprintln!("sd-fdisk: {info}");
            // SAFETY: always sound.
            unsafe { libc::_exit(134) }
        }));
    });
}

fn code(r: Result) -> c_int {
    r.map_or_else(|e| -(e as c_int), |()| 0)
}

fn allocated(s: impl Into<Vec<u8>>) -> *mut c_char {
    let s = CString::new(s).unwrap();
    // SAFETY: a string.
    unsafe { libc::strdup(s.as_ptr()) }
}

fn uuid(id: Id128) -> *mut c_char {
    allocated(id.to_uuid_string().to_uppercase())
}

unsafe fn bytes(s: *const c_char) -> Option<Vec<u8>> {
    // SAFETY: NULL or a string.
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_bytes().to_vec())
}

unsafe fn id(s: *const c_char) -> Result<Option<Id128>> {
    // SAFETY: as above.
    let Some(s) = (unsafe { bytes(s) }) else {
        return Ok(None);
    };
    let s = str::from_utf8(&s).or(Err(Errno::EINVAL))?;
    sd_id128_from_string(s).map(Some)
}

unsafe fn convert(pa: *const Partition) -> Result<FdiskPartition> {
    // SAFETY: a structure of the caller, with strings of it.
    unsafe {
        let pa = &*pa;
        Ok(FdiskPartition {
            partno: pa.partno.try_into().ok(),
            start: pa.start.try_into().ok(),
            size: pa.size.try_into().ok(),
            type_: id(pa.kind)?,
            uuid: id(pa.uuid)?,
            name: bytes(pa.name),
            attrs: bytes(pa.attrs).map(|a| String::from_utf8(a).unwrap()),
            size_explicit: pa.size_explicit != 0,
            partno_follow_default: pa.partno_follow_default != 0,
        })
    }
}

macro_rules! functions {
    ($(fn $name:ident($($arg:ident: $type:ty),*) $(-> $ret:ty)? $body:block)*) => {
        $(
            #[unsafe(no_mangle)]
            #[expect(clippy::undocumented_unsafe_blocks, reason = "each argument is as in unit-tests/libfdisk.c")]
            pub unsafe extern "C" fn $name($($arg: $type),*) $(-> $ret)? {
                unsafe { $body }
            }
        )*
    };
}

functions! {
    fn sd_fdisk_open(fd: c_int, name: *const c_char, readonly: c_int, sector_size: c_uint) -> *mut FdiskContext {
        install_hook();
        let name = CStr::from_ptr(name).to_str().unwrap();
        match FdiskContext::from_fd(BorrowedFd::borrow_raw(fd), name, readonly != 0, sector_size) {
            Ok(c) => Box::into_raw(Box::new(c)),
            Err(_) => null_mut(),
        }
    }

    fn sd_fdisk_close(c: *mut FdiskContext) {
        drop(Box::from_raw(c));
    }

    fn sd_fdisk_table(c: *mut FdiskContext, table: *mut Table) {
        let c = &*c;
        *table = Table {
            is_gpt: c.is_gpt().into(),
            first_lba: c.first_lba(),
            last_lba: c.last_lba(),
            nents: c.max_partitions() as u64,
            nparts: c.partitions().map_or(0, |p| p.len()) as u64,
        };
    }

    fn sd_fdisk_id(c: *mut FdiskContext) -> *mut c_char {
        (*c).disk_id().map_or(null_mut(), uuid)
    }

    fn sd_fdisk_create(c: *mut FdiskContext) -> c_int {
        code((*c).create_gpt())
    }

    fn sd_fdisk_set_id(c: *mut FdiskContext, new: *const c_char) -> c_int {
        code(id(new).and_then(|id| (*c).set_disk_id(id.unwrap())))
    }

    fn sd_fdisk_get(c: *mut FdiskContext, n: usize, pa: *mut Partition) -> c_int {
        let c = &*c;
        if n >= c.max_partitions() {
            return -libc::EINVAL;
        }
        let Ok(p) = c.partition(n) else {
            return 0;
        };
        *pa = Partition {
            partno: n as i64,
            start: p.start.unwrap() as i64,
            size: p.size.unwrap() as i64,
            kind: uuid(p.type_.unwrap()),
            uuid: uuid(p.uuid.unwrap()),
            name: allocated(p.name.unwrap_or_default()),
            attrs: p.attrs.map_or(null_mut(), allocated),
            size_explicit: 0,
            partno_follow_default: 0,
        };
        1
    }

    fn sd_fdisk_add(c: *mut FdiskContext, pa: *const Partition, n: *mut usize) -> c_int {
        match convert(pa).and_then(|pa| (*c).add_partition(&pa)) {
            Ok(partno) => {
                *n = partno;
                0
            }
            Err(e) => -(e as c_int),
        }
    }

    fn sd_fdisk_set(c: *mut FdiskContext, n: usize, pa: *const Partition) -> c_int {
        code(convert(pa).and_then(|pa| (*c).set_partition(n, &pa)))
    }

    fn sd_fdisk_del(c: *mut FdiskContext, n: usize) -> c_int {
        code((*c).delete_partition(n))
    }

    fn sd_fdisk_write(c: *mut FdiskContext) -> c_int {
        code((*c).write())
    }
}
