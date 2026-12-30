//! The kernel's code for the time, which needs no system call.
use crate::errno::check;
use crate::util::sys;
use core::ffi::{c_int, CStr};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, Ordering};
use libc::{clockid_t, timespec, Elf64_Ehdr, Elf64_Phdr, Elf64_Sym};

type Gettime = unsafe extern "C" fn(clockid_t, *mut timespec) -> c_int;
static GETTIME: AtomicPtr<()> = AtomicPtr::new(null_mut());

unsafe fn find(name: &CStr) -> Option<*mut ()> {
    let base = crate::start::aux(libc::AT_SYSINFO_EHDR);
    if base == 0 {
        return None;
    }
    let ehdr = &*(base as *const Elf64_Ehdr);
    let phdrs = core::slice::from_raw_parts(
        (base + ehdr.e_phoff as usize) as *const Elf64_Phdr,
        usize::from(ehdr.e_phnum),
    );
    let load = phdrs.iter().find(|p| p.p_type == libc::PT_LOAD)?;
    let at = base
        .wrapping_add(load.p_offset as usize)
        .wrapping_sub(load.p_vaddr as usize);
    let mut d = at
        .wrapping_add(phdrs.iter().find(|p| p.p_type == libc::PT_DYNAMIC)?.p_vaddr as usize)
        as *const [usize; 2];
    let (mut strings, mut symbols, mut hash, mut gnu_hash) = (0, 0, 0, 0);
    while (*d)[0] != 0 {
        let v = at.wrapping_add((*d)[1]);
        match (*d)[0] {
            4 => hash = v,
            5 => strings = v,
            6 => symbols = v,
            0x6fff_fef5 => gnu_hash = v,
            _ => {}
        }
        d = d.add(1);
    }
    let count = if hash != 0 {
        *(hash as *const u32).add(1)
    } else if gnu_hash != 0 {
        // The last chain ends with the last symbol.
        let h = gnu_hash as *const u32;
        let (buckets, first, bloom) = (*h, *h.add(1), *h.add(2));
        let bucket = h.add(4 + 2 * bloom as usize);
        let mut last = (0..buckets as usize)
            .map(|i| *bucket.add(i))
            .max()
            .unwrap_or(0);
        if last < first {
            return None;
        }
        let chain = bucket.add(buckets as usize);
        while *chain.add((last - first) as usize) & 1 == 0 {
            last += 1;
        }
        last + 1
    } else {
        return None;
    };
    for i in 0..count as usize {
        let s = &*(symbols as *const Elf64_Sym).add(i);
        if s.st_shndx != 0
            && s.st_value != 0
            && CStr::from_ptr((strings as *const core::ffi::c_char).add(s.st_name as usize)) == name
        {
            return Some(at.wrapping_add(s.st_value as usize) as *mut ());
        }
    }
    None
}

pub unsafe fn start() {
    if let Some(f) = find(c"__vdso_clock_gettime") {
        GETTIME.store(f, Ordering::Relaxed);
    }
}

#[no_mangle]
pub unsafe extern "C" fn clock_gettime(clock: clockid_t, t: *mut timespec) -> c_int {
    let f = GETTIME.load(Ordering::Relaxed);
    if !f.is_null() {
        let f: Gettime = core::mem::transmute(f);
        if f(clock, t) == 0 {
            return 0;
        }
    }
    check(sys!(libc::SYS_clock_gettime, clock, t)) as c_int
}
