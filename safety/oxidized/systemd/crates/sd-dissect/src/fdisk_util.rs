//! `src/shared/fdisk-util.c`: libfdisk, loaded when it is needed.
//!
//! The objects can only be made after [`dlopen_fdisk`] succeeded, and carry the library along.
//! Sizes and positions are in sectors.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_ulong, c_void};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr::{NonNull, null_mut};

use nix::fcntl::{OFlag, openat};
use nix::sys::stat::Mode;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::gpt::{
    SD_GPT_FLAG_LEGACY_BIOS_BOOTABLE, SD_GPT_FLAG_NO_BLOCK_IO_PROTOCOL,
    SD_GPT_FLAG_REQUIRED_PARTITION,
};
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::parse_util::safe_atou;
use sd_basic::{Errno, Result};

use crate::dissect_image::probe_sector_size_prefer_ioctl;

pub enum Ctx {}
pub enum Table {}
pub enum Pa {}
pub enum PartType {}
pub enum Ask {}

type AskCallback = unsafe extern "C" fn(*mut Ctx, *mut Ask, *mut c_void) -> c_int;

const FDISK_ASKTYPE_STRING: c_int = 7;

/// `enum fdisk_fielttype`
const FDISK_FIELD_DEVICE: c_int = 1;

/// `enum fdisk_labeltype`
pub const FDISK_DISKLABEL_GPT: c_int = 1 << 5;

sd_basic::dlsym_table! {
    pub struct LibFdisk("libfdisk.so.1") {
        fdisk_add_partition: fn(*mut Ctx, *mut Pa, *mut usize) -> c_int,
        fdisk_apply_table: fn(*mut Ctx, *mut Table) -> c_int,
        fdisk_ask_get_type: fn(*mut Ask) -> c_int,
        fdisk_ask_string_set_result: fn(*mut Ask, *mut c_char) -> c_int,
        fdisk_assign_device: fn(*mut Ctx, *const c_char, c_int) -> c_int,
        fdisk_assign_device_by_fd: fn(*mut Ctx, c_int, *const c_char, c_int) -> c_int,
        fdisk_create_disklabel: fn(*mut Ctx, *const c_char) -> c_int,
        fdisk_delete_partition: fn(*mut Ctx, usize) -> c_int,
        fdisk_get_devfd: fn(*mut Ctx) -> c_int,
        fdisk_get_disklabel_id: fn(*mut Ctx, *mut *mut c_char) -> c_int,
        fdisk_get_first_lba: fn(*mut Ctx) -> u64,
        fdisk_get_grain_size: fn(*mut Ctx) -> c_ulong,
        fdisk_get_last_lba: fn(*mut Ctx) -> u64,
        fdisk_get_npartitions: fn(*mut Ctx) -> usize,
        fdisk_get_nsectors: fn(*mut Ctx) -> u64,
        fdisk_get_partition: fn(*mut Ctx, usize, *mut *mut Pa) -> c_int,
        fdisk_get_partitions: fn(*mut Ctx, *mut *mut Table) -> c_int,
        fdisk_get_sector_size: fn(*mut Ctx) -> c_ulong,
        fdisk_has_label: fn(*mut Ctx) -> c_int,
        fdisk_is_labeltype: fn(*mut Ctx, c_int) -> c_int,
        fdisk_new_context: fn() -> *mut Ctx,
        fdisk_new_partition: fn() -> *mut Pa,
        fdisk_new_parttype: fn() -> *mut PartType,
        fdisk_partname: fn(*const c_char, usize) -> *mut c_char,
        fdisk_partition_get_attrs: fn(*mut Pa) -> *const c_char,
        fdisk_partition_get_end: fn(*mut Pa) -> u64,
        fdisk_partition_get_name: fn(*mut Pa) -> *const c_char,
        fdisk_partition_get_partno: fn(*mut Pa) -> usize,
        fdisk_partition_get_size: fn(*mut Pa) -> u64,
        fdisk_partition_get_start: fn(*mut Pa) -> u64,
        fdisk_partition_get_type: fn(*mut Pa) -> *mut PartType,
        fdisk_partition_get_uuid: fn(*mut Pa) -> *const c_char,
        fdisk_partition_has_end: fn(*mut Pa) -> c_int,
        fdisk_partition_has_partno: fn(*mut Pa) -> c_int,
        fdisk_partition_has_size: fn(*mut Pa) -> c_int,
        fdisk_partition_has_start: fn(*mut Pa) -> c_int,
        fdisk_partition_is_used: fn(*mut Pa) -> c_int,
        fdisk_partition_partno_follow_default: fn(*mut Pa, c_int) -> c_int,
        fdisk_partition_set_attrs: fn(*mut Pa, *const c_char) -> c_int,
        fdisk_partition_set_name: fn(*mut Pa, *const c_char) -> c_int,
        fdisk_partition_set_partno: fn(*mut Pa, usize) -> c_int,
        fdisk_partition_set_size: fn(*mut Pa, u64) -> c_int,
        fdisk_partition_set_start: fn(*mut Pa, u64) -> c_int,
        fdisk_partition_set_type: fn(*mut Pa, *mut PartType) -> c_int,
        fdisk_partition_set_uuid: fn(*mut Pa, *const c_char) -> c_int,
        fdisk_partition_size_explicit: fn(*mut Pa, c_int) -> c_int,
        fdisk_partition_to_string: fn(*mut Pa, *mut Ctx, c_int, *mut *mut c_char) -> c_int,
        fdisk_parttype_get_string: fn(*const PartType) -> *const c_char,
        fdisk_parttype_set_typestr: fn(*mut PartType, *const c_char) -> c_int,
        fdisk_ref_partition: fn(*mut Pa),
        fdisk_save_user_sector_size: fn(*mut Ctx, c_uint, c_uint) -> c_int,
        fdisk_set_ask: fn(*mut Ctx, Option<AskCallback>, *mut c_void) -> c_int,
        fdisk_set_disklabel_id: fn(*mut Ctx) -> c_int,
        fdisk_set_partition: fn(*mut Ctx, usize, *mut Pa) -> c_int,
        fdisk_table_get_nents: fn(*mut Table) -> usize,
        fdisk_table_get_partition: fn(*mut Table, usize) -> *mut Pa,
        fdisk_unref_context: fn(*mut Ctx),
        fdisk_unref_partition: fn(*mut Pa),
        fdisk_unref_parttype: fn(*mut PartType),
        fdisk_unref_table: fn(*mut Table),
        fdisk_write_disklabel: fn(*mut Ctx) -> c_int,
    }
}

pub fn dlopen_fdisk(log_level: i32) -> Result<&'static LibFdisk> {
    LibFdisk::get(log_level)
}

fn check(r: c_int) -> Result<c_int> {
    if r < 0 {
        Err(Errno::from_raw(-r))
    } else {
        Ok(r)
    }
}

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).ok().ok_or(Errno::EINVAL)
}

/// Text that stays owned by libfdisk.
///
/// # Safety
/// `p` is NULL or a string that is valid during the call.
unsafe fn borrowed(p: *const c_char) -> Option<String> {
    // SAFETY: as promised by the caller.
    (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
}

/// Text allocated by libfdisk for us.
///
/// # Safety
/// `p` is NULL or a string from malloc() that nobody else frees.
unsafe fn owned(p: *mut c_char) -> Option<String> {
    // SAFETY: as promised by the caller.
    let s = unsafe { borrowed(p) };
    // SAFETY: nobody else frees it, as promised by the caller. NULL is fine.
    unsafe { libc::free(p.cast()) };
    s
}

pub struct FdiskContext {
    c: NonNull<Ctx>,
    lib: &'static LibFdisk,
}

impl Drop for FdiskContext {
    fn drop(&mut self) {
        // SAFETY: the reference is ours.
        unsafe { (self.lib.fdisk_unref_context)(self.c.as_ptr()) }
    }
}

/// `fdisk_partname()`: the device node of a partition, whose number counts from 1.
pub fn fdisk_partname(dev: &str, partno: usize) -> Result<String> {
    let lib = dlopen_fdisk(sd_basic::log::LOG_DEBUG)?;
    let dev = cstring(dev)?;
    // SAFETY: the string is valid during the call.
    let name = unsafe { (lib.fdisk_partname)(dev.as_ptr(), partno) };
    // SAFETY: the function returns a new string from malloc(), or NULL.
    unsafe { owned(name) }.ok_or(Errno::ENOMEM)
}

impl FdiskContext {
    /// `fdisk_new_context()`
    pub fn new() -> Result<Self> {
        let lib = dlopen_fdisk(sd_basic::log::LOG_DEBUG)?;
        // SAFETY: no arguments, the result is ours.
        let c = NonNull::new(unsafe { (lib.fdisk_new_context)() }).ok_or(Errno::ENOMEM)?;
        Ok(Self { c, lib })
    }

    /// `fdisk_new_context_at()`. Without a path `dir_fd` is the device. A sector size of `None` is
    /// probed, one of 0 left to libfdisk.
    pub fn new_at(
        dir_fd: BorrowedFd,
        path: Option<&str>,
        read_only: bool,
        sector_size: Option<u32>,
    ) -> Result<Self> {
        let opened = match path.filter(|p| !p.is_empty()) {
            Some(path) => {
                let access = if read_only {
                    OFlag::O_RDONLY
                } else {
                    OFlag::O_RDWR
                };
                Some(openat(
                    dir_fd,
                    path,
                    access | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )?)
            }
            None => None,
        };
        let fd = opened.as_ref().map_or(dir_fd, std::os::fd::AsFd::as_fd);

        let c = Self::new()?;
        let sector_size = match sector_size {
            Some(size) => size,
            None => probe_sector_size_prefer_ioctl(fd)?.0,
        };
        if sector_size != 0 {
            c.save_user_sector_size(0, sector_size)?;
        }
        let path = cstring(&format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
        // SAFETY: context and string are valid.
        check(unsafe {
            (c.lib.fdisk_assign_device)(c.c.as_ptr(), path.as_ptr(), read_only.into())
        })?;
        Ok(c)
    }

    /// 0 leaves the size as it is.
    pub fn save_user_sector_size(&self, phy: u32, log: u32) -> Result {
        // SAFETY: the context is valid.
        check(unsafe { (self.lib.fdisk_save_user_sector_size)(self.c.as_ptr(), phy, log) })
            .map(drop)
    }

    /// The descriptor has to stay open as long as the context. The name is for messages.
    pub fn assign_device_by_fd(&self, fd: BorrowedFd, name: &str, read_only: bool) -> Result {
        let name = cstring(name)?;
        // SAFETY: context and string are valid.
        check(unsafe {
            (self.lib.fdisk_assign_device_by_fd)(
                self.c.as_ptr(),
                fd.as_raw_fd(),
                name.as_ptr(),
                read_only.into(),
            )
        })
        .map(drop)
    }

    /// The descriptor belongs to the context, or to whoever assigned it.
    pub fn get_devfd(&self) -> BorrowedFd<'_> {
        // SAFETY: the context is valid.
        let fd = unsafe { (self.lib.fdisk_get_devfd)(self.c.as_ptr()) };
        // SAFETY: the context has a device assigned, whose descriptor is open as long as it exists.
        unsafe { BorrowedFd::borrow_raw(fd) }
    }

    pub fn create_disklabel(&self, name: &str) -> Result {
        let name = cstring(name)?;
        // SAFETY: context and string are valid.
        check(unsafe { (self.lib.fdisk_create_disklabel)(self.c.as_ptr(), name.as_ptr()) })
            .map(drop)
    }

    pub fn write_disklabel(&self) -> Result {
        // SAFETY: the context is valid.
        check(unsafe { (self.lib.fdisk_write_disklabel)(self.c.as_ptr()) }).map(drop)
    }

    pub fn has_label(&self) -> Result<bool> {
        // SAFETY: the context is valid.
        check(unsafe { (self.lib.fdisk_has_label)(self.c.as_ptr()) }).map(|r| r > 0)
    }

    pub fn is_labeltype(&self, labeltype: c_int) -> bool {
        // SAFETY: the context is valid.
        unsafe { (self.lib.fdisk_is_labeltype)(self.c.as_ptr(), labeltype) != 0 }
    }

    pub fn get_sector_size(&self) -> u64 {
        // SAFETY: the context is valid.
        unsafe { (self.lib.fdisk_get_sector_size)(self.c.as_ptr()) }
    }

    pub fn get_grain_size(&self) -> u64 {
        // SAFETY: the context is valid.
        unsafe { (self.lib.fdisk_get_grain_size)(self.c.as_ptr()) }
    }

    pub fn get_first_lba(&self) -> u64 {
        // SAFETY: the context is valid.
        unsafe { (self.lib.fdisk_get_first_lba)(self.c.as_ptr()) }
    }

    pub fn get_last_lba(&self) -> u64 {
        // SAFETY: the context is valid.
        unsafe { (self.lib.fdisk_get_last_lba)(self.c.as_ptr()) }
    }

    pub fn get_nsectors(&self) -> u64 {
        // SAFETY: the context is valid.
        unsafe { (self.lib.fdisk_get_nsectors)(self.c.as_ptr()) }
    }

    /// How many the table has room for.
    pub fn get_npartitions(&self) -> usize {
        // SAFETY: the context is valid.
        unsafe { (self.lib.fdisk_get_npartitions)(self.c.as_ptr()) }
    }

    pub fn get_partition(&self, partno: usize) -> Result<FdiskPartition> {
        let mut p = null_mut();
        // SAFETY: the pointers are valid. The result has a reference for us.
        check(unsafe { (self.lib.fdisk_get_partition)(self.c.as_ptr(), partno, &raw mut p) })?;
        let p = NonNull::new(p).ok_or(Errno::EIO)?;
        Ok(FdiskPartition { p, lib: self.lib })
    }

    /// `fdisk_get_partitions()`, and what is in the table.
    pub fn get_partitions(&self) -> Result<Vec<Result<FdiskPartition>>> {
        let mut t = null_mut();
        // SAFETY: the pointers are valid.
        check(unsafe { (self.lib.fdisk_get_partitions)(self.c.as_ptr(), &raw mut t) })?;
        // SAFETY: the call above succeeded, hence there is a table, and it is ours.
        let n = unsafe { (self.lib.fdisk_table_get_nents)(t) };
        let entries = (0..n)
            .map(|i| {
                // SAFETY: the table is ours until it is dropped below.
                let p = unsafe { (self.lib.fdisk_table_get_partition)(t, i) };
                let p = NonNull::new(p).ok_or(Errno::EIO)?;
                // SAFETY: the partition is valid as long as the table, and gets a reference for us.
                unsafe { (self.lib.fdisk_ref_partition)(p.as_ptr()) };
                Ok(FdiskPartition { p, lib: self.lib })
            })
            .collect();
        // SAFETY: the reference is ours, and not used any more.
        unsafe { (self.lib.fdisk_unref_table)(t) };
        Ok(entries)
    }

    pub fn set_partition(&self, partno: usize, p: &FdiskPartition) -> Result {
        // SAFETY: context and partition are valid.
        check(unsafe { (self.lib.fdisk_set_partition)(self.c.as_ptr(), partno, p.p.as_ptr()) })
            .map(drop)
    }

    pub fn add_partition(&self, p: &FdiskPartition) -> Result<usize> {
        let mut partno = 0;
        // SAFETY: the pointers are valid.
        check(unsafe {
            (self.lib.fdisk_add_partition)(self.c.as_ptr(), p.p.as_ptr(), &raw mut partno)
        })?;
        Ok(partno)
    }

    pub fn delete_partition(&self, partno: usize) -> Result {
        // SAFETY: the context is valid.
        check(unsafe { (self.lib.fdisk_delete_partition)(self.c.as_ptr(), partno) }).map(drop)
    }

    /// `fdisk_get_disklabel_id_as_id128()`
    pub fn get_disklabel_id(&self) -> Result<Id128> {
        let mut ids = null_mut();
        // SAFETY: the pointers are valid.
        check(unsafe { (self.lib.fdisk_get_disklabel_id)(self.c.as_ptr(), &raw mut ids) })?;
        // SAFETY: the call above succeeded, and leaves a string from malloc() to us, or NULL.
        let id = unsafe { owned(ids) };
        sd_id128_from_string(&id.ok_or(Errno::ENXIO)?)
    }

    /// `fdisk_set_disklabel_id_as_id128()`
    pub fn set_disklabel_id(&self, id: Id128) -> Result {
        let data = (&raw const id).cast_mut().cast();
        // SAFETY: the data is valid until the callback is taken out again below.
        check(unsafe {
            (self.lib.fdisk_set_ask)(self.c.as_ptr(), Some(disklabel_id_ask_cb), data)
        })?;
        // SAFETY: the context is valid, and so is the data of its callback.
        let r = check(unsafe { (self.lib.fdisk_set_disklabel_id)(self.c.as_ptr()) });
        // SAFETY: the context is valid, NULL means no callback.
        unsafe { (self.lib.fdisk_set_ask)(self.c.as_ptr(), None, null_mut()) };
        r.map(drop)
    }
}

/// The only question libfdisk has in fdisk_set_disklabel_id() is the new UUID.
unsafe extern "C" fn disklabel_id_ask_cb(_: *mut Ctx, ask: *mut Ask, data: *mut c_void) -> c_int {
    let Ok(lib) = dlopen_fdisk(sd_basic::log::LOG_DEBUG) else {
        return -libc::EINVAL;
    };
    // SAFETY: libfdisk calls this with a valid question.
    if unsafe { (lib.fdisk_ask_get_type)(ask) } != FDISK_ASKTYPE_STRING {
        return -libc::EINVAL;
    }
    // SAFETY: the data is what set_disklabel_id() gave to libfdisk, and outlives the callback.
    let id = unsafe { *data.cast::<Id128>() };
    let Ok(id) = CString::new(id.to_uuid_string()) else {
        return -libc::EINVAL;
    };
    // libfdisk frees it, hence it has to come from malloc().
    // SAFETY: the string is valid.
    let copy = unsafe { libc::strdup(id.as_ptr()) };
    if copy.is_null() {
        return -libc::ENOMEM;
    }
    // SAFETY: the question is valid, and the string from malloc().
    let r = unsafe { (lib.fdisk_ask_string_set_result)(ask, copy) };
    if r < 0 {
        // SAFETY: libfdisk did not take the string, hence it is still ours.
        unsafe { libc::free(copy.cast()) };
        return r;
    }
    0
}

/// A reference to a `struct fdisk_partition`.
pub struct FdiskPartition {
    p: NonNull<Pa>,
    lib: &'static LibFdisk,
}

impl Clone for FdiskPartition {
    fn clone(&self) -> Self {
        // SAFETY: the partition is valid.
        unsafe { (self.lib.fdisk_ref_partition)(self.p.as_ptr()) };
        Self { ..*self }
    }
}

impl Drop for FdiskPartition {
    fn drop(&mut self) {
        // SAFETY: the reference is ours.
        unsafe { (self.lib.fdisk_unref_partition)(self.p.as_ptr()) }
    }
}

macro_rules! getters {
    ($($name:ident -> $ret:ty = $symbol:ident;)*) => {
        $(pub fn $name(&self) -> $ret {
            // SAFETY: the partition is valid.
            unsafe { (self.lib.$symbol)(self.p.as_ptr()) }
        })*
    };
}

macro_rules! has {
    ($($name:ident = $symbol:ident;)*) => {
        $(pub fn $name(&self) -> bool {
            // SAFETY: the partition is valid.
            unsafe { (self.lib.$symbol)(self.p.as_ptr()) > 0 }
        })*
    };
}

impl FdiskPartition {
    /// `fdisk_new_partition()`
    pub fn new() -> Result<Self> {
        let lib = dlopen_fdisk(sd_basic::log::LOG_DEBUG)?;
        // SAFETY: no arguments, the result is ours.
        let p = NonNull::new(unsafe { (lib.fdisk_new_partition)() }).ok_or(Errno::ENOMEM)?;
        Ok(Self { p, lib })
    }

    getters! {
        get_start -> u64 = fdisk_partition_get_start;
        get_size -> u64 = fdisk_partition_get_size;
        get_end -> u64 = fdisk_partition_get_end;
        get_partno -> usize = fdisk_partition_get_partno;
    }

    has! {
        has_start = fdisk_partition_has_start;
        has_size = fdisk_partition_has_size;
        has_end = fdisk_partition_has_end;
        has_partno = fdisk_partition_has_partno;
        is_used = fdisk_partition_is_used;
    }

    fn get_string(&self, get: unsafe extern "C" fn(*mut Pa) -> *const c_char) -> Option<String> {
        // SAFETY: the partition is valid, and all callers pass a function that only reads it.
        let s = unsafe { get(self.p.as_ptr()) };
        // SAFETY: the string belongs to the partition, which is not changed meanwhile.
        unsafe { borrowed(s) }
    }

    /// The label. `None` also if it is empty.
    pub fn get_name(&self) -> Option<String> {
        self.get_string(self.lib.fdisk_partition_get_name)
            .filter(|s| !s.is_empty())
    }

    /// `fdisk_partition_get_uuid_as_id128()`
    pub fn get_uuid(&self) -> Result<Id128> {
        let id = self.get_string(self.lib.fdisk_partition_get_uuid);
        sd_id128_from_string(&id.ok_or(Errno::ENXIO)?)
    }

    /// `fdisk_partition_get_type_as_id128()`
    pub fn get_type(&self) -> Result<Id128> {
        // SAFETY: the partition is valid.
        let t = unsafe { (self.lib.fdisk_partition_get_type)(self.p.as_ptr()) };
        if t.is_null() {
            return Err(Errno::ENXIO);
        }
        // SAFETY: the partition has a reference to its type.
        let id = unsafe { (self.lib.fdisk_parttype_get_string)(t) };
        // SAFETY: the string belongs to the type.
        let id = unsafe { borrowed(id) };
        sd_id128_from_string(&id.ok_or(Errno::ENXIO)?)
    }

    /// `fdisk_partition_get_attrs_as_uint64()`
    pub fn get_attrs(&self) -> Result<u64> {
        self.get_string(self.lib.fdisk_partition_get_attrs)
            .map_or(Ok(0), |attrs| attrs_from_string(&attrs))
    }

    /// `fdisk_partition_to_string()` with `FDISK_FIELD_DEVICE`: the device node of the partition, which does not
    /// exist if the context is about a plain file.
    pub fn get_device(&self, c: &FdiskContext) -> Result<Option<String>> {
        let mut device = null_mut();
        // SAFETY: partition and context are valid, and so is the pointer.
        let r = unsafe {
            (self.lib.fdisk_partition_to_string)(
                self.p.as_ptr(),
                c.c.as_ptr(),
                FDISK_FIELD_DEVICE,
                &raw mut device,
            )
        };
        // SAFETY: the function leaves a string from malloc() to us, or NULL.
        let device = unsafe { owned(device) };
        check(r).map(|_| device)
    }

    pub fn set_name(&self, name: &str) -> Result {
        self.set_string(self.lib.fdisk_partition_set_name, name)
    }

    pub fn set_uuid(&self, id: Id128) -> Result {
        self.set_string(self.lib.fdisk_partition_set_uuid, &id.to_uuid_string())
    }

    /// `fdisk_partition_set_attrs_as_uint64()`. libfdisk takes numbers only for bits from 48 on. With a lower one in
    /// the mask a new partition silently gets no flags at all, in upstream's programs too.
    pub fn set_attrs(&self, flags: u64) -> Result {
        self.set_string(self.lib.fdisk_partition_set_attrs, &attrs_to_string(flags))
    }

    fn set_string(
        &self,
        set: unsafe extern "C" fn(*mut Pa, *const c_char) -> c_int,
        s: &str,
    ) -> Result {
        let s = cstring(s)?;
        // SAFETY: partition and string are valid, libfdisk copies the string.
        check(unsafe { set(self.p.as_ptr(), s.as_ptr()) }).map(drop)
    }

    pub fn set_start(&self, start: u64) -> Result {
        // SAFETY: the partition is valid.
        check(unsafe { (self.lib.fdisk_partition_set_start)(self.p.as_ptr(), start) }).map(drop)
    }

    pub fn set_size(&self, size: u64) -> Result {
        // SAFETY: the partition is valid.
        check(unsafe { (self.lib.fdisk_partition_set_size)(self.p.as_ptr(), size) }).map(drop)
    }

    pub fn set_partno(&self, partno: usize) -> Result {
        // SAFETY: the partition is valid.
        check(unsafe { (self.lib.fdisk_partition_set_partno)(self.p.as_ptr(), partno) }).map(drop)
    }

    /// Takes the size as it is, without aligning the end.
    pub fn size_explicit(&self, enable: bool) -> Result {
        // SAFETY: the partition is valid.
        check(unsafe { (self.lib.fdisk_partition_size_explicit)(self.p.as_ptr(), enable.into()) })
            .map(drop)
    }

    pub fn partno_follow_default(&self, enable: bool) -> Result {
        // SAFETY: the partition is valid.
        check(unsafe {
            (self.lib.fdisk_partition_partno_follow_default)(self.p.as_ptr(), enable.into())
        })
        .map(drop)
    }

    /// `fdisk_new_parttype()`, `fdisk_parttype_set_typestr()` and `fdisk_partition_set_type()`
    pub fn set_type(&self, id: Id128) -> Result {
        let id = cstring(&id.to_uuid_string())?;
        // SAFETY: no arguments, the result is ours.
        let t = unsafe { (self.lib.fdisk_new_parttype)() };
        if t.is_null() {
            return Err(Errno::ENOMEM);
        }
        // SAFETY: the type is ours, and the string valid.
        let r = check(unsafe { (self.lib.fdisk_parttype_set_typestr)(t, id.as_ptr()) }).and_then(
            // SAFETY: partition and type are valid, the partition takes a reference of its own.
            |_| check(unsafe { (self.lib.fdisk_partition_set_type)(self.p.as_ptr(), t) }),
        );
        // SAFETY: the reference is ours, and not used any more.
        unsafe { (self.lib.fdisk_unref_parttype)(t) };
        r.map(drop)
    }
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

    /// On a plain file, which needs no privileges. Without libfdisk nothing is tested.
    #[test]
    fn a_table_is_read_back_as_written() {
        use std::os::fd::AsFd;
        if dlopen_fdisk(sd_basic::log::LOG_DEBUG).is_err() {
            eprintln!("libfdisk is not available, nothing tested");
            return;
        }
        let disk = Id128::make("0f0a2c5bd8be4f3d8b1d1c2a7ce8a801");
        let id = Id128::make("7a5b8e6d15b04cf7a5d3b1a0c4f4e002");
        let type_ = sd_basic::gpt::SD_GPT_LINUX_GENERIC;

        let fd = sd_basic::tmpfile_util::open_tmpfile_unlinkable(None, OFlag::O_RDWR).unwrap();
        nix::unistd::ftruncate(&fd, 16 << 20).unwrap();

        let c = FdiskContext::new_at(fd.as_fd(), None, false, Some(512)).unwrap();
        assert_eq!(c.has_label(), Ok(false));
        c.create_disklabel("gpt").unwrap();
        assert!(c.is_labeltype(FDISK_DISKLABEL_GPT));
        c.set_disklabel_id(disk).unwrap();

        let p = FdiskPartition::new().unwrap();
        p.set_type(type_).unwrap();
        p.set_uuid(id).unwrap();
        p.set_name("a label").unwrap();
        p.set_attrs(1 << 63 | 1 << 60).unwrap();
        p.set_start(2048).unwrap();
        p.size_explicit(true).unwrap();
        p.set_size(4096).unwrap();
        p.set_partno(3).unwrap();
        c.add_partition(&p).unwrap();
        c.write_disklabel().unwrap();
        drop((p, c));

        // The sector size is found through the table this time.
        let c = FdiskContext::new_at(fd.as_fd(), None, true, None).unwrap();
        assert_eq!(c.get_sector_size(), 512);
        assert_eq!(c.get_disklabel_id(), Ok(disk));
        let partitions = c.get_partitions().unwrap();
        assert_eq!(partitions.len(), 1);
        let p = partitions[0].as_ref().unwrap().clone();
        // The path of the context is the one in /proc of a descriptor that is long closed.
        let device = p.get_device(&c).unwrap().unwrap();
        assert!(
            device.starts_with("/proc/self/fd/") && device.ends_with("p4"),
            "{device}"
        );
        drop(partitions);
        assert!(p.is_used() && p.has_start() && p.has_size() && p.has_partno());
        assert_eq!(
            (p.get_start(), p.get_size(), p.get_partno()),
            (2048, 4096, 3)
        );
        assert_eq!(p.get_name().as_deref(), Some("a label"));
        assert_eq!(p.get_uuid(), Ok(id));
        assert_eq!(p.get_type(), Ok(type_));
        assert_eq!(p.get_attrs(), Ok(1 << 63 | 1 << 60));
        assert_eq!(fdisk_partname("/dev/sda", 4).as_deref(), Ok("/dev/sda4"));
        assert_eq!(
            fdisk_partname("/dev/nvme0n1", 4).as_deref(),
            Ok("/dev/nvme0n1p4")
        );
    }
}
