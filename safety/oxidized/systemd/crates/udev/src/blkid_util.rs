//! `src/shared/blkid-util.h`: libblkid, which knows many more formats than the prober of sd-dissect. Upstream loads it
//! with dlopen() as well.

use std::ffi::{CStr, CString, c_char, c_int, c_ulonglong, c_void};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr::{null, null_mut};

use sd_basic::dlsym_table;
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result};

pub const BLKID_SUBLKS_LABEL: c_int = 1 << 1;
pub const BLKID_SUBLKS_UUID: c_int = 1 << 3;
pub const BLKID_SUBLKS_TYPE: c_int = 1 << 5;
pub const BLKID_SUBLKS_SECTYPE: c_int = 1 << 6;
pub const BLKID_SUBLKS_USAGE: c_int = 1 << 7;
pub const BLKID_SUBLKS_VERSION: c_int = 1 << 8;
pub const BLKID_SUBLKS_FSINFO: c_int = 1 << 11;
pub const BLKID_USAGE_RAID: c_int = 1 << 2;
pub const BLKID_PARTS_ENTRY_DETAILS: c_int = 1 << 2;
const BLKID_FLTR_NOTIN: c_int = 1;

dlsym_table! {
    pub struct LibBlkid("libblkid.so.1") {
        blkid_new_probe: fn() -> *mut c_void,
        blkid_free_probe: fn(*mut c_void),
        blkid_probe_set_hint: fn(*mut c_void, *const c_char, u64) -> c_int,
        blkid_probe_set_superblocks_flags: fn(*mut c_void, c_int) -> c_int,
        blkid_probe_filter_superblocks_usage: fn(*mut c_void, c_int, c_int) -> c_int,
        blkid_probe_set_device: fn(*mut c_void, c_int, i64, i64) -> c_int,
        blkid_probe_enable_partitions: fn(*mut c_void, c_int) -> c_int,
        blkid_probe_enable_superblocks: fn(*mut c_void, c_int) -> c_int,
        blkid_probe_set_partitions_flags: fn(*mut c_void, c_int) -> c_int,
        blkid_do_fullprobe: fn(*mut c_void) -> c_int,
        blkid_do_safeprobe: fn(*mut c_void) -> c_int,
        blkid_probe_lookup_value: fn(*mut c_void, *const c_char, *mut *const c_char, *mut usize) -> c_int,
        blkid_probe_get_size: fn(*mut c_void) -> i64,
        blkid_probe_is_wholedisk: fn(*mut c_void) -> c_int,
        blkid_probe_numof_values: fn(*mut c_void) -> c_int,
        blkid_probe_get_value: fn(*mut c_void, c_int, *mut *const c_char, *mut *const c_char, *mut usize) -> c_int,
        blkid_safe_string: fn(*const c_char, *mut c_char, usize) -> c_int,
        blkid_encode_string: fn(*const c_char, *mut c_char, usize) -> c_int,
        blkid_probe_get_partitions: fn(*mut c_void) -> *mut c_void,
        blkid_partlist_numof_partitions: fn(*mut c_void) -> c_int,
        blkid_partlist_get_partition: fn(*mut c_void, c_int) -> *mut c_void,
        blkid_partlist_devno_to_partition: fn(*mut c_void, libc::dev_t) -> *mut c_void,
        blkid_partition_get_uuid: fn(*mut c_void) -> *const c_char,
        blkid_partition_get_type_string: fn(*mut c_void) -> *const c_char,
        blkid_partition_get_name: fn(*mut c_void) -> *const c_char,
        blkid_partition_get_flags: fn(*mut c_void) -> c_ulonglong,
    }
}

/// `errno_or_else()`: libblkid does not always say what is wrong.
fn errno_or_else(fallback: Errno) -> Errno {
    match Errno::last() {
        Errno::UnknownErrno => fallback,
        e => e,
    }
}

/// # Safety
///
/// `s` is null or a string that lives until this returns.
unsafe fn copy_string(s: *const c_char) -> Option<String> {
    if s.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees it.
    let s = unsafe { CStr::from_ptr(s) };
    Some(s.to_string_lossy().into_owned())
}

pub struct BlkidProbe {
    lib: &'static LibBlkid,
    pr: *mut c_void,
}

impl Drop for BlkidProbe {
    fn drop(&mut self) {
        // SAFETY: the probe is ours, and not used again.
        unsafe { (self.lib.blkid_free_probe)(self.pr) }
    }
}

/// An entry of the partition table.
pub struct BlkidPartition {
    pub uuid: Result<Id128>,
    pub type_id: Result<Id128>,
    pub name: Option<String>,
    pub flags: u64,
}

impl BlkidProbe {
    pub fn new() -> Result<Self> {
        let lib = LibBlkid::get(LOG_DEBUG)?;
        Errno::clear();
        // SAFETY: takes nothing, and returns null or a probe that is ours.
        let pr = unsafe { (lib.blkid_new_probe)() };
        if pr.is_null() {
            Err(errno_or_else(Errno::ENOMEM))
        } else {
            Ok(Self { lib, pr })
        }
    }

    /// Calls a function of the library that takes nothing but the probe.
    fn call<R>(&self, f: unsafe extern "C" fn(*mut c_void) -> R) -> R {
        // SAFETY: only functions of the table that take a probe are passed, and ours is valid as long as `self` is.
        unsafe { f(self.pr) }
    }

    fn call_with(&self, f: unsafe extern "C" fn(*mut c_void, c_int) -> c_int, arg: c_int) -> c_int {
        // SAFETY: as in call(), and the other argument is a flag or a set of flags.
        unsafe { f(self.pr, arg) }
    }

    fn check(r: c_int, fallback: Errno) -> Result {
        if r < 0 {
            Err(errno_or_else(fallback))
        } else {
            Ok(())
        }
    }

    pub fn set_hint(&self, hint: &str) -> Result {
        let hint = CString::new(hint).ok().ok_or(Errno::EINVAL)?;
        Errno::clear();
        // SAFETY: the probe is valid, and the library copies the string.
        let r = unsafe { (self.lib.blkid_probe_set_hint)(self.pr, hint.as_ptr(), 0) };
        Self::check(r, Errno::ENOMEM)
    }

    pub fn set_superblocks_flags(&self, flags: c_int) {
        self.call_with(self.lib.blkid_probe_set_superblocks_flags, flags);
    }

    /// Leaves out superblocks that have this use.
    pub fn filter_out_usage(&self, usage: c_int) {
        // SAFETY: the probe is valid, the other arguments are numbers.
        unsafe {
            (self.lib.blkid_probe_filter_superblocks_usage)(self.pr, BLKID_FLTR_NOTIN, usage)
        };
    }

    /// The descriptor has to stay open.
    pub fn set_device(&self, fd: BorrowedFd<'_>, offset: i64) -> Result {
        Errno::clear();
        // SAFETY: the probe is valid. A descriptor that is closed too early only makes reading fail.
        let r = unsafe { (self.lib.blkid_probe_set_device)(self.pr, fd.as_raw_fd(), offset, 0) };
        Self::check(r, Errno::ENOMEM)
    }

    pub fn enable_partitions(&self, enable: bool) {
        self.call_with(self.lib.blkid_probe_enable_partitions, enable.into());
    }

    pub fn enable_superblocks(&self, enable: bool) {
        self.call_with(self.lib.blkid_probe_enable_superblocks, enable.into());
    }

    pub fn set_partitions_flags(&self, flags: c_int) {
        self.call_with(self.lib.blkid_probe_set_partitions_flags, flags);
    }

    pub fn do_fullprobe(&self) -> Result {
        Errno::clear();
        Self::check(self.call(self.lib.blkid_do_fullprobe), Errno::EIO)
    }

    /// An error too if several things were found that exclude each other.
    pub fn do_safeprobe(&self) -> Result {
        Errno::clear();
        Self::check(self.call(self.lib.blkid_do_safeprobe), Errno::EIO)
    }

    pub fn has_value(&self, name: &CStr) -> bool {
        // SAFETY: the probe is valid, and the library does not write to pointers that are null.
        let r = unsafe {
            (self.lib.blkid_probe_lookup_value)(self.pr, name.as_ptr(), null_mut(), null_mut())
        };
        r == 0
    }

    pub fn size(&self) -> i64 {
        self.call(self.lib.blkid_probe_get_size)
    }

    pub fn is_wholedisk(&self) -> bool {
        self.call(self.lib.blkid_probe_is_wholedisk) != 0
    }

    /// Names and values of everything that was found.
    pub fn values(&self) -> Result<Vec<(String, CString)>> {
        Errno::clear();
        let n = self.call(self.lib.blkid_probe_numof_values);
        if n < 0 {
            return Err(errno_or_else(Errno::ENOMEM));
        }
        let value = |i| {
            let (mut name, mut data) = (null(), null());
            // SAFETY: the probe is valid, and both pointers may be written to.
            let r = unsafe {
                (self.lib.blkid_probe_get_value)(
                    self.pr,
                    i,
                    &raw mut name,
                    &raw mut data,
                    null_mut(),
                )
            };
            if r < 0 || data.is_null() {
                return None;
            }
            // SAFETY: a string of the probe, which stays as it is until something is probed again.
            let name = unsafe { copy_string(name) }?;
            // SAFETY: the same, and it is not null.
            let data = unsafe { CStr::from_ptr(data) };
            Some((name, data.to_owned()))
        };
        Ok((0..n).filter_map(value).collect())
    }

    fn convert(
        f: unsafe extern "C" fn(*const c_char, *mut c_char, usize) -> c_int,
        s: &CStr,
        size: usize,
    ) -> String {
        let mut buf = vec![0u8; size];
        // SAFETY: both functions write no more than the size of the buffer that they are told.
        unsafe { f(s.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        CStr::from_bytes_until_nul(&buf)
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }

    /// Without what is not printable, for people. In a buffer of `size`.
    pub fn safe_string(&self, s: &CStr, size: usize) -> String {
        Self::convert(self.lib.blkid_safe_string, s, size)
    }

    /// With `\x20` and the like, for file names.
    pub fn encode_string(&self, s: &CStr, size: usize) -> String {
        Self::convert(self.lib.blkid_encode_string, s, size)
    }

    fn partition(&self, p: *mut c_void) -> BlkidPartition {
        let string = |f: unsafe extern "C" fn(*mut c_void) -> *const c_char| {
            // SAFETY: only functions that take a partition are passed, and `p` is one of this probe.
            let s = unsafe { f(p) };
            // SAFETY: null, or a string that lives as long as the partition.
            unsafe { copy_string(s) }
        };
        let id = |s: Option<String>| {
            s.filter(|s| !s.is_empty())
                .map_or(Err(Errno::ENXIO), |s| sd_id128_from_string(&s))
        };
        BlkidPartition {
            uuid: id(string(self.lib.blkid_partition_get_uuid)),
            type_id: id(string(self.lib.blkid_partition_get_type_string)),
            name: string(self.lib.blkid_partition_get_name),
            // SAFETY: `p` is a partition of this probe.
            flags: unsafe { (self.lib.blkid_partition_get_flags)(p) },
        }
    }

    fn partlist(&self) -> Result<*mut c_void> {
        Errno::clear();
        let pl = self.call(self.lib.blkid_probe_get_partitions);
        if pl.is_null() {
            Err(errno_or_else(Errno::ENOMEM))
        } else {
            Ok(pl)
        }
    }

    pub fn partitions(&self) -> Result<Vec<BlkidPartition>> {
        let pl = self.partlist()?;
        // SAFETY: the list belongs to the probe, and is not null.
        let n = unsafe { (self.lib.blkid_partlist_numof_partitions)(pl) };
        // SAFETY: the same, and a number that is too large gives null.
        let get = |i| unsafe { (self.lib.blkid_partlist_get_partition)(pl, i) };
        Ok((0..n)
            .map(get)
            .filter(|p| !p.is_null())
            .map(|p| self.partition(p))
            .collect())
    }

    pub fn partition_by_devnum(&self, devnum: libc::dev_t) -> Result<Option<BlkidPartition>> {
        let pl = self.partlist()?;
        // SAFETY: the list belongs to the probe, and is not null.
        let p = unsafe { (self.lib.blkid_partlist_devno_to_partition)(pl, devnum) };
        Ok((!p.is_null()).then(|| self.partition(p)))
    }
}
