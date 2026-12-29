//! libfdisk itself, loaded from `$LIBFDISK`.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_ulong, c_void};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr::null_mut;

use sd_basic::id128::Id128;
use sd_fdisk::FdiskPartition;

use super::{Side, State};

macro_rules! functions {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        #[expect(clippy::struct_field_names, reason = "the names of the library")]
        pub struct LibFdisk { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?),* }

        impl LibFdisk {
            pub fn load() -> Self {
                let path = std::env::var("LIBFDISK").expect("$LIBFDISK");
                let path = CString::new(path).unwrap();
                // SAFETY: the path is a string, and loading libfdisk runs nothing that matters.
                let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW) };
                assert!(!library.is_null(), "cannot load $LIBFDISK");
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

type P = *mut c_void;

functions! {
    fdisk_add_partition: fn(P, P, *mut usize) -> c_int;
    fdisk_assign_device_by_fd: fn(P, c_int, *const c_char, c_int) -> c_int;
    fdisk_create_disklabel: fn(P, *const c_char) -> c_int;
    fdisk_delete_partition: fn(P, usize) -> c_int;
    fdisk_get_disklabel_id: fn(P, *mut *mut c_char) -> c_int;
    fdisk_get_first_lba: fn(P) -> u64;
    fdisk_get_grain_size: fn(P) -> c_ulong;
    fdisk_get_last_lba: fn(P) -> u64;
    fdisk_get_npartitions: fn(P) -> usize;
    fdisk_get_nsectors: fn(P) -> u64;
    fdisk_get_partitions: fn(P, *mut P) -> c_int;
    fdisk_get_sector_size: fn(P) -> c_ulong;
    fdisk_has_label: fn(P) -> c_int;
    fdisk_is_labeltype: fn(P, c_int) -> c_int;
    fdisk_new_context: fn() -> P;
    fdisk_new_partition: fn() -> P;
    fdisk_new_parttype: fn() -> P;
    fdisk_partname: fn(*const c_char, usize) -> *mut c_char;
    fdisk_partition_get_attrs: fn(P) -> *const c_char;
    fdisk_partition_get_end: fn(P) -> u64;
    fdisk_partition_get_name: fn(P) -> *const c_char;
    fdisk_partition_get_partno: fn(P) -> usize;
    fdisk_partition_get_size: fn(P) -> u64;
    fdisk_partition_get_start: fn(P) -> u64;
    fdisk_partition_get_type: fn(P) -> P;
    fdisk_partition_get_uuid: fn(P) -> *const c_char;
    fdisk_partition_has_end: fn(P) -> c_int;
    fdisk_partition_has_size: fn(P) -> c_int;
    fdisk_partition_has_start: fn(P) -> c_int;
    fdisk_partition_partno_follow_default: fn(P, c_int) -> c_int;
    fdisk_partition_set_attrs: fn(P, *const c_char) -> c_int;
    fdisk_partition_set_name: fn(P, *const c_char) -> c_int;
    fdisk_partition_set_partno: fn(P, usize) -> c_int;
    fdisk_partition_set_size: fn(P, u64) -> c_int;
    fdisk_partition_set_start: fn(P, u64) -> c_int;
    fdisk_partition_set_type: fn(P, P) -> c_int;
    fdisk_partition_set_uuid: fn(P, *const c_char) -> c_int;
    fdisk_partition_size_explicit: fn(P, c_int) -> c_int;
    fdisk_parttype_get_string: fn(P) -> *const c_char;
    fdisk_parttype_set_typestr: fn(P, *const c_char) -> c_int;
    fdisk_save_user_sector_size: fn(P, c_uint, c_uint) -> c_int;
    fdisk_set_disklabel_id_from_string: fn(P, *const c_char) -> c_int;
    fdisk_set_partition: fn(P, usize, P) -> c_int;
    fdisk_table_get_nents: fn(P) -> usize;
    fdisk_table_get_partition: fn(P, usize) -> P;
    fdisk_unref_context: fn(P);
    fdisk_unref_partition: fn(P);
    fdisk_unref_parttype: fn(P);
    fdisk_unref_table: fn(P);
    fdisk_write_disklabel: fn(P) -> c_int;
}

/// Calls a function of the header with arguments that are as it says.
macro_rules! call {
    ($lib:expr, $function:ident($($arg:expr),*)) => {{
        // SAFETY: the pointers are those that the library gave us, or to something that lives here.
        unsafe { ($lib.$function)($($arg),*) }
    }};
}

fn text(s: *const c_char) -> Option<Vec<u8>> {
    if s.is_null() {
        return None;
    }
    // SAFETY: a string of the library, which is not changed meanwhile.
    Some(unsafe { CStr::from_ptr(s) }.to_bytes().to_vec())
}

/// Like [`text`], for a string from malloc() that is ours.
fn owned(s: *mut c_char) -> Option<Vec<u8>> {
    let copy = text(s);
    // SAFETY: the string is ours, and not used any more.
    unsafe { libc::free(s.cast()) };
    copy
}

fn id(text: Option<Vec<u8>>) -> Option<Id128> {
    String::from_utf8(text?).ok()?.parse().ok()
}

pub struct Theirs<'a> {
    lib: &'a LibFdisk,
    c: P,
}

impl Drop for Theirs<'_> {
    fn drop(&mut self) {
        call!(self.lib, fdisk_unref_context(self.c));
    }
}

impl LibFdisk {
    pub fn partname(&self, dev: &str, partno: usize) -> String {
        let dev = CString::new(dev).unwrap();
        let name = owned(call!(self, fdisk_partname(dev.as_ptr(), partno)));
        String::from_utf8(name.unwrap()).unwrap()
    }

    fn read_partition(&self, p: P) -> FdiskPartition {
        let kind = call!(self, fdisk_partition_get_type(p));
        let end = (call!(self, fdisk_partition_has_end(p)) != 0)
            .then(|| call!(self, fdisk_partition_get_end(p)));
        let pa = FdiskPartition {
            partno: Some(call!(self, fdisk_partition_get_partno(p))),
            start: (call!(self, fdisk_partition_has_start(p)) != 0)
                .then(|| call!(self, fdisk_partition_get_start(p))),
            size: (call!(self, fdisk_partition_has_size(p)) != 0)
                .then(|| call!(self, fdisk_partition_get_size(p))),
            type_: id(text(call!(self, fdisk_parttype_get_string(kind)))),
            uuid: id(text(call!(self, fdisk_partition_get_uuid(p)))),
            name: text(call!(self, fdisk_partition_get_name(p))),
            attrs: text(call!(self, fdisk_partition_get_attrs(p)))
                .map(|attrs| String::from_utf8(attrs).unwrap()),
            size_explicit: true,
            partno_follow_default: false,
        };
        assert_eq!(pa.end(), end);
        pa
    }

    /// A new one that says the same.
    fn make_partition(&self, pa: &FdiskPartition) -> P {
        let p = call!(self, fdisk_new_partition());
        let string = |s: &[u8]| CString::new(s).unwrap();
        if let Some(partno) = pa.partno {
            call!(self, fdisk_partition_set_partno(p, partno));
        }
        if let Some(start) = pa.start {
            call!(self, fdisk_partition_set_start(p, start));
        }
        if let Some(size) = pa.size {
            call!(self, fdisk_partition_set_size(p, size));
        }
        if let Some(type_) = pa.type_ {
            let t = call!(self, fdisk_new_parttype());
            let type_ = string(type_.to_uuid_string().as_bytes());
            call!(self, fdisk_parttype_set_typestr(t, type_.as_ptr()));
            call!(self, fdisk_partition_set_type(p, t));
            call!(self, fdisk_unref_parttype(t));
        }
        if let Some(uuid) = pa.uuid {
            let uuid = string(uuid.to_uuid_string().as_bytes());
            call!(self, fdisk_partition_set_uuid(p, uuid.as_ptr()));
        }
        if let Some(name) = &pa.name {
            let name = string(name);
            call!(self, fdisk_partition_set_name(p, name.as_ptr()));
        }
        if let Some(attrs) = &pa.attrs {
            let attrs = string(attrs.as_bytes());
            call!(self, fdisk_partition_set_attrs(p, attrs.as_ptr()));
        }
        call!(
            self,
            fdisk_partition_size_explicit(p, pa.size_explicit.into())
        );
        call!(
            self,
            fdisk_partition_partno_follow_default(p, pa.partno_follow_default.into())
        );
        p
    }
}

fn check(r: c_int) -> Result<(), i32> {
    if r < 0 { Err(-r) } else { Ok(()) }
}

impl<'a> Side<'a> for Theirs<'a> {
    type Library = LibFdisk;

    fn open(
        lib: &'a LibFdisk,
        fd: BorrowedFd<'_>,
        is_read_only: bool,
        sector_size: u32,
    ) -> Result<Self, i32> {
        let c = Self {
            lib,
            c: call!(lib, fdisk_new_context()),
        };
        if sector_size != 0 {
            check(call!(lib, fdisk_save_user_sector_size(c.c, 0, sector_size)))?;
        }
        check(call!(
            lib,
            fdisk_assign_device_by_fd(c.c, fd.as_raw_fd(), c"disk".as_ptr(), is_read_only.into())
        ))?;
        Ok(c)
    }

    fn state(&self) -> State {
        const GPT: c_int = 1 << 5;
        let is_gpt = call!(self.lib, fdisk_is_labeltype(self.c, GPT)) != 0;
        let mut id_text = null_mut();
        if is_gpt {
            assert_eq!(
                call!(self.lib, fdisk_get_disklabel_id(self.c, &raw mut id_text)),
                0
            );
        }
        State {
            has_label: call!(self.lib, fdisk_has_label(self.c)) != 0,
            is_gpt,
            sector_size: call!(self.lib, fdisk_get_sector_size(self.c)),
            grain: call!(self.lib, fdisk_get_grain_size(self.c)),
            first_lba: call!(self.lib, fdisk_get_first_lba(self.c)),
            last_lba: call!(self.lib, fdisk_get_last_lba(self.c)),
            sectors: call!(self.lib, fdisk_get_nsectors(self.c)),
            room: call!(self.lib, fdisk_get_npartitions(self.c)),
            id: id(owned(id_text)),
            partitions: if is_gpt {
                self.partitions()
            } else {
                Vec::new()
            },
        }
    }

    fn partitions(&self) -> Vec<FdiskPartition> {
        let mut t = null_mut();
        assert_eq!(call!(self.lib, fdisk_get_partitions(self.c, &raw mut t)), 0);
        let partitions = (0..call!(self.lib, fdisk_table_get_nents(t)))
            .map(|i| {
                self.lib
                    .read_partition(call!(self.lib, fdisk_table_get_partition(t, i)))
            })
            .collect();
        call!(self.lib, fdisk_unref_table(t));
        partitions
    }

    fn create(&mut self) -> Result<(), i32> {
        check(call!(
            self.lib,
            fdisk_create_disklabel(self.c, c"gpt".as_ptr())
        ))
    }

    fn set_id(&mut self, id: Id128) -> Result<(), i32> {
        let id = CString::new(id.to_uuid_string()).unwrap();
        check(call!(
            self.lib,
            fdisk_set_disklabel_id_from_string(self.c, id.as_ptr())
        ))
    }

    fn add(&mut self, pa: &FdiskPartition) -> Result<usize, i32> {
        let p = self.lib.make_partition(pa);
        let mut partno = usize::MAX;
        let r = call!(self.lib, fdisk_add_partition(self.c, p, &raw mut partno));
        call!(self.lib, fdisk_unref_partition(p));
        check(r).map(|()| partno)
    }

    fn set(&mut self, partno: usize, pa: &FdiskPartition) -> Result<(), i32> {
        let p = self.lib.make_partition(pa);
        let r = call!(self.lib, fdisk_set_partition(self.c, partno, p));
        call!(self.lib, fdisk_unref_partition(p));
        check(r)
    }

    fn delete(&mut self, partno: usize) -> Result<(), i32> {
        check(call!(self.lib, fdisk_delete_partition(self.c, partno)))
    }

    fn write(&mut self) -> Result<(), i32> {
        check(call!(self.lib, fdisk_write_disklabel(self.c)))
    }
}
