//! libblkid itself, loaded from `$LIBBLKID`.

use std::ffi::{CStr, CString, c_char, c_int, c_ulonglong, c_void};
use std::fmt::Write as _;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr::null;

use super::{Mode, Question, write_partition, write_partition_table, write_value};

macro_rules! functions {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        #[expect(clippy::struct_field_names, reason = "the names of the library")]
        pub struct LibBlkid { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?),* }

        impl LibBlkid {
            pub fn load() -> Self {
                let path = std::env::var("LIBBLKID").expect("$LIBBLKID");
                let path = CString::new(path).unwrap();
                // SAFETY: the path is a string, and loading libblkid runs nothing that matters.
                let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW) };
                assert!(!library.is_null(), "cannot load $LIBBLKID");
                let symbol = |name: &CStr| {
                    // SAFETY: the library is loaded, and the name a string.
                    let p = unsafe { libc::dlsym(library, name.as_ptr()) };
                    assert!(!p.is_null(), "{name:?} is missing");
                    p
                };
                Self {
                    $($name: {
                        let name = CString::new(stringify!($name)).unwrap();
                        // SAFETY: the declaration is that of the header.
                        unsafe {
                            std::mem::transmute::<
                                *mut c_void,
                                unsafe extern "C" fn($($arg),*) $(-> $ret)?,
                            >(symbol(&name))
                        }
                    }),*
                }
            }
        }
    };
}

functions! {
    blkid_new_probe: fn() -> *mut c_void;
    blkid_free_probe: fn(*mut c_void);
    blkid_probe_set_hint: fn(*mut c_void, *const c_char, u64) -> c_int;
    blkid_probe_set_sectorsize: fn(*mut c_void, u32) -> c_int;
    blkid_probe_set_superblocks_flags: fn(*mut c_void, c_int) -> c_int;
    blkid_probe_filter_superblocks_usage: fn(*mut c_void, c_int, c_int) -> c_int;
    blkid_probe_set_device: fn(*mut c_void, c_int, i64, i64) -> c_int;
    blkid_probe_enable_partitions: fn(*mut c_void, c_int) -> c_int;
    blkid_probe_set_partitions_flags: fn(*mut c_void, c_int) -> c_int;
    blkid_do_fullprobe: fn(*mut c_void) -> c_int;
    blkid_do_probe: fn(*mut c_void) -> c_int;
    blkid_do_safeprobe: fn(*mut c_void) -> c_int;
    blkid_do_wipe: fn(*mut c_void, c_int) -> c_int;
    blkid_probe_numof_values: fn(*mut c_void) -> c_int;
    blkid_probe_get_value: fn(*mut c_void, c_int, *mut *const c_char, *mut *const u8, *mut usize) -> c_int;
    blkid_safe_string: fn(*const c_char, *mut c_char, usize) -> c_int;
    blkid_encode_string: fn(*const c_char, *mut c_char, usize) -> c_int;
    blkid_probe_get_partitions: fn(*mut c_void) -> *mut c_void;
    blkid_partlist_numof_partitions: fn(*mut c_void) -> c_int;
    blkid_partlist_get_table: fn(*mut c_void) -> *mut c_void;
    blkid_partlist_get_partition: fn(*mut c_void, c_int) -> *mut c_void;
    blkid_parttable_get_type: fn(*mut c_void) -> *const c_char;
    blkid_parttable_get_id: fn(*mut c_void) -> *const c_char;
    blkid_parttable_get_offset: fn(*mut c_void) -> i64;
    blkid_partition_get_table: fn(*mut c_void) -> *mut c_void;
    blkid_partition_get_uuid: fn(*mut c_void) -> *const c_char;
    blkid_partition_get_type: fn(*mut c_void) -> c_int;
    blkid_partition_get_type_string: fn(*mut c_void) -> *const c_char;
    blkid_partition_get_name: fn(*mut c_void) -> *const c_char;
    blkid_partition_get_flags: fn(*mut c_void) -> c_ulonglong;
    blkid_partition_get_partno: fn(*mut c_void) -> c_int;
    blkid_partition_get_start: fn(*mut c_void) -> i64;
    blkid_partition_get_size: fn(*mut c_void) -> i64;
}

fn text(s: *const c_char) -> String {
    if s.is_null() {
        return String::new();
    }
    // SAFETY: a string of the library, which it does not change while the probe is not used.
    let s = unsafe { CStr::from_ptr(s) };
    s.to_string_lossy().into_owned()
}

/// Calls a function of the header with arguments that are as it says.
macro_rules! call {
    ($lib:expr, $function:ident($($arg:expr),*)) => {{
        // SAFETY: the pointers are those that the library gave us for this probe, or to something that lives here.
        unsafe { ($lib.$function)($($arg),*) }
    }};
}

impl LibBlkid {
    /// Everything that its probe says, as text.
    pub fn ask(&self, fd: BorrowedFd<'_>, q: &Question) -> String {
        let pr = call!(self, blkid_new_probe());
        let out = self.ask_probe(pr, fd, q);
        call!(self, blkid_free_probe(pr));
        out
    }

    fn ask_probe(&self, pr: *mut c_void, fd: BorrowedFd<'_>, q: &Question) -> String {
        let mut out = String::new();
        if let Some(offset) = q.session_offset {
            call!(
                self,
                blkid_probe_set_hint(pr, c"session_offset".as_ptr(), offset)
            );
        }
        let (offset, size) = (q.offset as i64, q.size as i64);
        if call!(
            self,
            blkid_probe_set_device(pr, fd.as_raw_fd(), offset, size)
        ) != 0
        {
            return "no device".to_owned();
        }
        if q.sector_size != 0 {
            call!(self, blkid_probe_set_sectorsize(pr, q.sector_size));
        }
        call!(self, blkid_probe_enable_partitions(pr, 1));
        call!(
            self,
            blkid_probe_set_superblocks_flags(pr, q.superblock_flags.bits() as c_int)
        );
        call!(
            self,
            blkid_probe_set_partitions_flags(pr, q.partition_flags.bits() as c_int)
        );
        if q.no_raid {
            call!(self, blkid_probe_filter_superblocks_usage(pr, 1, 1 << 2));
        }
        match q.mode {
            Mode::Safe | Mode::Full => {
                let result = if q.mode == Mode::Safe {
                    call!(self, blkid_do_safeprobe(pr))
                } else {
                    call!(self, blkid_do_fullprobe(pr))
                };
                let _ = writeln!(out, "result {}", result.max(-1));
                if result == 0 {
                    self.write_values(&mut out, pr);
                }
                self.write_partitions(&mut out, pr);
            }
            Mode::EachOne | Mode::Wipe => {
                for _ in 0..200 {
                    let result = call!(self, blkid_do_probe(pr));
                    let _ = writeln!(out, "result {result}");
                    if result != 0 {
                        break;
                    }
                    self.write_values(&mut out, pr);
                    if q.mode == Mode::Wipe {
                        assert_eq!(call!(self, blkid_do_wipe(pr, 0)), 0);
                    }
                }
            }
        }
        out
    }

    fn write_values(&self, out: &mut String, pr: *mut c_void) {
        for i in 0..call!(self, blkid_probe_numof_values(pr)) {
            let (mut name, mut data, mut len) = (null(), null(), 0);
            let r = call!(
                self,
                blkid_probe_get_value(pr, i, &raw mut name, &raw mut data, &raw mut len)
            );
            assert_eq!(r, 0);
            // SAFETY: the library says that the value has this length.
            let data = unsafe { std::slice::from_raw_parts(data, len) };
            write_value(out, &text(name), data);
        }
    }

    fn write_partitions(&self, out: &mut String, pr: *mut c_void) {
        let list = call!(self, blkid_probe_get_partitions(pr));
        if list.is_null() {
            out.push_str("no partitions\n");
            return;
        }
        let table = call!(self, blkid_partlist_get_table(list));
        if !table.is_null() {
            write_partition_table(
                out,
                &text(call!(self, blkid_parttable_get_type(table))),
                call!(self, blkid_parttable_get_offset(table)) as u64,
                &text(call!(self, blkid_parttable_get_id(table))),
            );
        }
        for i in 0..call!(self, blkid_partlist_numof_partitions(list)) {
            let p = call!(self, blkid_partlist_get_partition(list, i));
            let table = call!(self, blkid_partition_get_table(p));
            write_partition(
                out,
                call!(self, blkid_partition_get_partno(p)),
                call!(self, blkid_partition_get_start(p)),
                call!(self, blkid_partition_get_size(p)),
                call!(self, blkid_partition_get_type(p)),
                &text(call!(self, blkid_partition_get_type_string(p))),
                call!(self, blkid_partition_get_flags(p)),
                &text(call!(self, blkid_partition_get_uuid(p))),
                &text(call!(self, blkid_partition_get_name(p))),
                &text(call!(self, blkid_parttable_get_type(table))),
            );
        }
    }

    /// The text for people, and the one for file names unless that did not fit.
    pub fn encodings(&self, s: &[u8], size: usize) -> (String, Option<String>) {
        let s = CString::new(s).unwrap();
        let convert = |f: unsafe extern "C" fn(*const c_char, *mut c_char, usize) -> c_int| {
            let mut buf = vec![0u8; size];
            // SAFETY: a string, and a buffer of the size that is given with it.
            let r = unsafe { f(s.as_ptr(), buf.as_mut_ptr().cast(), size) };
            let text = CStr::from_bytes_until_nul(&buf).ok().filter(|_| r == 0)?;
            Some(text.to_string_lossy().into_owned())
        };
        (
            convert(self.blkid_safe_string).unwrap(),
            convert(self.blkid_encode_string),
        )
    }
}
