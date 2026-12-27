//! `src/shared/blkid-util.h`: libblkid itself, loaded with dlopen() as upstream does it.
//!
//! It knows many more formats than [`crate::blkid_util`], which has only what dissection needs. So this is what has
//! to be asked before anything is formatted or wiped.

use std::ffi::{CStr, CString, c_char, c_int, c_ulonglong, c_void};
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::ptr::{null, null_mut};

use sd_basic::dlsym_table;
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::parse_util::safe_atou64;
use sd_basic::{Errno, Result};

pub const BLKID_SUBLKS_LABEL: c_int = 1 << 1;
pub const BLKID_SUBLKS_UUID: c_int = 1 << 3;
pub const BLKID_SUBLKS_TYPE: c_int = 1 << 5;
pub const BLKID_SUBLKS_SECTYPE: c_int = 1 << 6;
pub const BLKID_SUBLKS_USAGE: c_int = 1 << 7;
pub const BLKID_SUBLKS_VERSION: c_int = 1 << 8;
pub const BLKID_SUBLKS_MAGIC: c_int = 1 << 9;
pub const BLKID_SUBLKS_BADCSUM: c_int = 1 << 10;
pub const BLKID_SUBLKS_FSINFO: c_int = 1 << 11;
pub const BLKID_USAGE_RAID: c_int = 1 << 2;
pub const BLKID_PARTS_ENTRY_DETAILS: c_int = 1 << 2;
pub const BLKID_PARTS_MAGIC: c_int = 1 << 3;
pub const BLKID_FLTR_NOTIN: c_int = 1;
pub const BLKID_FLTR_ONLYIN: c_int = 2;

dlsym_table! {
    pub struct LibBlkid("libblkid.so.1") {
        blkid_new_probe: fn() -> *mut c_void,
        blkid_free_probe: fn(*mut c_void),
        blkid_probe_set_hint: fn(*mut c_void, *const c_char, u64) -> c_int,
        blkid_probe_set_sectorsize: fn(*mut c_void, u32) -> c_int,
        blkid_probe_set_superblocks_flags: fn(*mut c_void, c_int) -> c_int,
        blkid_probe_filter_superblocks_type: fn(*mut c_void, c_int, *mut *mut c_char) -> c_int,
        blkid_probe_filter_superblocks_usage: fn(*mut c_void, c_int, c_int) -> c_int,
        blkid_probe_set_device: fn(*mut c_void, c_int, i64, i64) -> c_int,
        blkid_probe_get_fd: fn(*mut c_void) -> c_int,
        blkid_probe_enable_partitions: fn(*mut c_void, c_int) -> c_int,
        blkid_probe_enable_superblocks: fn(*mut c_void, c_int) -> c_int,
        blkid_probe_set_partitions_flags: fn(*mut c_void, c_int) -> c_int,
        blkid_do_fullprobe: fn(*mut c_void) -> c_int,
        blkid_do_probe: fn(*mut c_void) -> c_int,
        blkid_do_safeprobe: fn(*mut c_void) -> c_int,
        blkid_do_wipe: fn(*mut c_void, c_int) -> c_int,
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
        blkid_partition_get_type: fn(*mut c_void) -> c_int,
        blkid_partition_get_type_string: fn(*mut c_void) -> *const c_char,
        blkid_partition_get_name: fn(*mut c_void) -> *const c_char,
        blkid_partition_get_flags: fn(*mut c_void) -> c_ulonglong,
        blkid_partition_get_partno: fn(*mut c_void) -> c_int,
        blkid_partition_get_start: fn(*mut c_void) -> i64,
        blkid_partition_get_size: fn(*mut c_void) -> i64,
    }
}

pub fn dlopen_libblkid(log_level: i32) -> Result<&'static LibBlkid> {
    LibBlkid::get(log_level)
}

/// `errno_or_else()`: libblkid does not always say what is wrong.
fn errno_or_else(fallback: Errno) -> Errno {
    match Errno::last() {
        Errno::UnknownErrno => fallback,
        e => e,
    }
}

fn check(r: c_int, fallback: Errno) -> Result<c_int> {
    if r < 0 {
        Err(errno_or_else(fallback))
    } else {
        Ok(r)
    }
}

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).or(Err(Errno::EINVAL))
}

/// An entry of the partition table. `ENXIO` in place of an ID means that there is none.
#[derive(Clone, Debug)]
pub struct BlkidPartition {
    pub partno: i32,
    /// In units of 512 bytes, like the size.
    pub start: i64,
    pub size: i64,
    pub uuid: Result<Id128>,
    pub type_: i32,
    pub type_id: Result<Id128>,
    pub name: Option<String>,
    pub flags: u64,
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

/// A call of a function of the library that gets the probe. The arguments are numbers, or pointers that are valid for
/// the duration of the call.
macro_rules! blkid {
    ($self:expr, $function:ident $(, $arg:expr)*) => {{
        // SAFETY: `$self` keeps the probe alive, and the arguments are as the header of the library has them.
        unsafe { ($self.lib.$function)($self.pr $(, $arg)*) }
    }};
}

/// The same for a function that gets a list of partitions, or one of them. They belong to the probe.
macro_rules! blkid_part {
    ($self:expr, $function:ident, $object:expr $(, $arg:expr)*) => {{
        // SAFETY: `$object` came from the probe, which `$self` keeps alive, and nothing was probed since.
        unsafe { ($self.lib.$function)($object $(, $arg)*) }
    }};
}

impl BlkidProbe {
    pub fn new(log_level: i32) -> Result<Self> {
        let lib = dlopen_libblkid(log_level)?;
        Errno::clear();
        // SAFETY: it takes nothing, and returns a probe that is ours, or null.
        let pr = unsafe { (lib.blkid_new_probe)() };
        if pr.is_null() {
            Err(errno_or_else(Errno::ENOMEM))
        } else {
            Ok(Self { lib, pr })
        }
    }

    /// All of it from `offset` on if `size` is 0. The descriptor has to stay open.
    pub fn set_device(&self, fd: BorrowedFd<'_>, offset: u64, size: u64) -> Result {
        let (Ok(offset), Ok(size)) = (i64::try_from(offset), i64::try_from(size)) else {
            return Err(Errno::EINVAL);
        };
        Errno::clear();
        // A positive value means that the device is not there.
        match blkid!(self, blkid_probe_set_device, fd.as_raw_fd(), offset, size) {
            0 => Ok(()),
            _ => Err(errno_or_else(Errno::ENOMEM)),
        }
    }

    pub fn fd(&self) -> RawFd {
        blkid!(self, blkid_probe_get_fd)
    }

    pub fn set_hint(&self, hint: &str) -> Result {
        let hint = cstring(hint)?;
        Errno::clear();
        let r = blkid!(self, blkid_probe_set_hint, hint.as_ptr(), 0);
        check(r, Errno::ENOMEM).map(drop)
    }

    pub fn set_sectorsize(&self, sector_size: u32) -> Result {
        Errno::clear();
        let r = blkid!(self, blkid_probe_set_sectorsize, sector_size);
        check(r, Errno::EIO).map(drop)
    }

    pub fn enable_superblocks(&self, enable: bool) -> Result {
        Errno::clear();
        let r = blkid!(self, blkid_probe_enable_superblocks, enable.into());
        check(r, Errno::EIO).map(drop)
    }

    pub fn set_superblocks_flags(&self, flags: c_int) -> Result {
        Errno::clear();
        let r = blkid!(self, blkid_probe_set_superblocks_flags, flags);
        check(r, Errno::EIO).map(drop)
    }

    /// `BLKID_FLTR_ONLYIN` or `BLKID_FLTR_NOTIN`
    pub fn filter_superblocks_type(&self, filter: c_int, names: &[&str]) -> Result {
        let names = names
            .iter()
            .map(|n| cstring(n))
            .collect::<Result<Vec<_>>>()?;
        let mut p: Vec<*mut c_char> = names.iter().map(|n| n.as_ptr().cast_mut()).collect();
        p.push(null_mut());
        Errno::clear();
        let r = blkid!(
            self,
            blkid_probe_filter_superblocks_type,
            filter,
            p.as_mut_ptr()
        );
        check(r, Errno::EINVAL).map(drop)
    }

    pub fn filter_superblocks_usage(&self, filter: c_int, usage: c_int) -> Result {
        Errno::clear();
        let r = blkid!(self, blkid_probe_filter_superblocks_usage, filter, usage);
        check(r, Errno::EIO).map(drop)
    }

    pub fn enable_partitions(&self, enable: bool) -> Result {
        Errno::clear();
        let r = blkid!(self, blkid_probe_enable_partitions, enable.into());
        check(r, Errno::EIO).map(drop)
    }

    pub fn set_partitions_flags(&self, flags: c_int) -> Result {
        Errno::clear();
        let r = blkid!(self, blkid_probe_set_partitions_flags, flags);
        check(r, Errno::EIO).map(drop)
    }

    /// Returns whether anything was found.
    pub fn do_fullprobe(&self) -> Result<bool> {
        Errno::clear();
        check(blkid!(self, blkid_do_fullprobe), Errno::EIO).map(|r| r == 0)
    }

    /// Looks for the next thing, and returns whether there was one.
    pub fn do_probe(&self) -> Result<bool> {
        Errno::clear();
        check(blkid!(self, blkid_do_probe), Errno::EIO).map(|r| r == 0)
    }

    /// Returns whether anything was found, `EUCLEAN` if several things were that exclude each other.
    pub fn do_safeprobe(&self) -> Result<bool> {
        Errno::clear();
        match blkid!(self, blkid_do_safeprobe) {
            -2 => Err(Errno::EUCLEAN),
            r => check(r, Errno::EIO).map(|r| r == 0),
        }
    }

    /// Erases what [`Self::do_probe`] found. Needs a descriptor for writing.
    pub fn do_wipe(&self, dry_run: bool) -> Result {
        Errno::clear();
        check(blkid!(self, blkid_do_wipe, dry_run.into()), Errno::EIO).map(drop)
    }

    pub fn lookup_value(&self, name: &CStr) -> Option<String> {
        let mut data = null();
        let r = blkid!(
            self,
            blkid_probe_lookup_value,
            name.as_ptr(),
            &raw mut data,
            null_mut()
        );
        if r < 0 { None } else { self.string(data) }
    }

    /// `ENXIO` if there is no such value.
    pub fn lookup_value_id128(&self, name: &CStr) -> Result<Id128> {
        sd_id128_from_string(&self.lookup_value(name).ok_or(Errno::ENXIO)?)
    }

    pub fn lookup_value_u64(&self, name: &CStr) -> Result<u64> {
        safe_atou64(&self.lookup_value(name).ok_or(Errno::ENXIO)?)
    }

    pub fn size(&self) -> i64 {
        blkid!(self, blkid_probe_get_size)
    }

    pub fn is_wholedisk(&self) -> bool {
        blkid!(self, blkid_probe_is_wholedisk) != 0
    }

    /// Names and values of everything that was found.
    pub fn values(&self) -> Result<Vec<(String, CString)>> {
        Errno::clear();
        let n = check(blkid!(self, blkid_probe_numof_values), Errno::ENOMEM)?;
        let value = |i| {
            let (mut name, mut data) = (null(), null());
            let r = blkid!(
                self,
                blkid_probe_get_value,
                i,
                &raw mut name,
                &raw mut data,
                null_mut()
            );
            if r < 0 {
                return None;
            }
            Some((self.string(name)?, self.c_string(data)?.to_owned()))
        };
        Ok((0..n).filter_map(value).collect())
    }

    /// A string that the library returned, which belongs to the probe, or null.
    fn c_string(&self, s: *const c_char) -> Option<&CStr> {
        // SAFETY: the string is terminated, and stays there until the next time something is probed.
        (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) })
    }

    fn string(&self, s: *const c_char) -> Option<String> {
        Some(self.c_string(s)?.to_string_lossy().into_owned())
    }

    fn convert(
        f: unsafe extern "C" fn(*const c_char, *mut c_char, usize) -> c_int,
        s: &CStr,
        size: usize,
    ) -> String {
        let mut buf = vec![0u8; size];
        // SAFETY: `f` reads a string, and writes at most the size it is given.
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
        let id = |s: *const c_char| {
            self.string(s)
                .filter(|s| !s.is_empty())
                .map_or(Err(Errno::ENXIO), |s| sd_id128_from_string(&s))
        };
        BlkidPartition {
            partno: blkid_part!(self, blkid_partition_get_partno, p),
            start: blkid_part!(self, blkid_partition_get_start, p),
            size: blkid_part!(self, blkid_partition_get_size, p),
            uuid: id(blkid_part!(self, blkid_partition_get_uuid, p)),
            type_: blkid_part!(self, blkid_partition_get_type, p),
            type_id: id(blkid_part!(self, blkid_partition_get_type_string, p)),
            name: self.string(blkid_part!(self, blkid_partition_get_name, p)),
            flags: blkid_part!(self, blkid_partition_get_flags, p),
        }
    }

    fn partlist(&self) -> Result<*mut c_void> {
        Errno::clear();
        let pl = blkid!(self, blkid_probe_get_partitions);
        if pl.is_null() {
            Err(errno_or_else(Errno::ENOMEM))
        } else {
            Ok(pl)
        }
    }

    pub fn partitions(&self) -> Result<Vec<BlkidPartition>> {
        let pl = self.partlist()?;
        let n = blkid_part!(self, blkid_partlist_numof_partitions, pl);
        Ok((0..n)
            .map(|i| blkid_part!(self, blkid_partlist_get_partition, pl, i))
            .filter(|p| !p.is_null())
            .map(|p| self.partition(p))
            .collect())
    }

    pub fn partition_by_devnum(&self, devnum: libc::dev_t) -> Result<Option<BlkidPartition>> {
        let pl = self.partlist()?;
        let p = blkid_part!(self, blkid_partlist_devno_to_partition, pl, devnum);
        Ok((!p.is_null()).then(|| self.partition(p)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_basic::log::LOG_DEBUG;
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileExt;

    #[test]
    fn swap_and_partition_table() {
        let Ok(b) = BlkidProbe::new(LOG_DEBUG) else {
            eprintln!("libblkid is not here, nothing tested");
            return;
        };
        let f = std::fs::File::from(sd_basic::memfd_util::memfd_new(Some("libblkid")).unwrap());
        f.set_len(1 << 20).unwrap();
        let mut page = vec![0u8; 4096];
        page[1024] = 1;
        page[1028..1032].copy_from_slice(&255u32.to_le_bytes());
        page[4086..].copy_from_slice(b"SWAPSPACE2");
        f.write_all_at(&page, 0).unwrap();

        b.set_device(f.as_fd(), 0, 0).unwrap();
        b.enable_superblocks(true).unwrap();
        b.set_superblocks_flags(BLKID_SUBLKS_TYPE).unwrap();
        assert_eq!(b.do_safeprobe(), Ok(true));
        assert_eq!(b.lookup_value(c"TYPE").as_deref(), Some("swap"));
        assert_eq!(b.lookup_value(c"UUID"), None);
        assert_eq!(b.lookup_value_id128(c"UUID"), Err(Errno::ENXIO));

        let b = BlkidProbe::new(LOG_DEBUG).unwrap();
        b.set_device(f.as_fd(), 8192, 0).unwrap();
        assert_eq!(b.do_safeprobe(), Ok(false));
        assert_eq!(b.size(), (1 << 20) - 8192);

        let b = BlkidProbe::new(LOG_DEBUG).unwrap();
        b.set_device(f.as_fd(), 0, 0).unwrap();
        b.set_superblocks_flags(BLKID_SUBLKS_MAGIC | BLKID_SUBLKS_BADCSUM)
            .unwrap();
        assert_eq!(b.do_probe(), Ok(true));
        b.do_wipe(false).unwrap();
        assert_eq!(b.do_probe(), Ok(false));
        let mut magic = [1u8; 10];
        f.read_exact_at(&mut magic, 4086).unwrap();
        assert_eq!(magic, [0u8; 10]);
    }
}
