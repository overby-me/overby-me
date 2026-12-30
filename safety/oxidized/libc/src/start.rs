//! From the kernel to `main()`, and back out of `exit()`.
use crate::sync::Lock;
use crate::util::sys;
use core::cell::UnsafeCell;
use core::ffi::{c_char, c_int, c_ulong, c_void};
use core::ptr::{null, null_mut};
use libc::{Elf64_Phdr, PT_DYNAMIC, PT_GNU_RELRO, PT_TLS};

type Main = unsafe extern "C" fn(c_int, *mut *mut c_char, *mut *mut c_char) -> c_int;

extern "C" {
    fn main(argc: c_int, argv: *mut *mut c_char, envp: *mut *mut c_char) -> c_int;
    static __preinit_array_start: [Main; 0];
    static __preinit_array_end: [Main; 0];
    static __init_array_start: [Main; 0];
    static __init_array_end: [Main; 0];
    static __fini_array_start: [unsafe extern "C" fn(); 0];
    static __fini_array_end: [unsafe extern "C" fn(); 0];
}

/// What the kernel says about this process, by the number of the entry.
struct Auxv(UnsafeCell<[usize; 52]>);
// SAFETY: written once, before there is a second thread.
unsafe impl Sync for Auxv {}
static AUXV: Auxv = Auxv(UnsafeCell::new([0; 52]));

/// The program's image.
#[derive(Clone, Copy)]
pub struct Image {
    pub base: usize,
    pub phdrs: *const Elf64_Phdr,
    pub count: usize,
}

struct Shared<T>(UnsafeCell<T>);
// SAFETY: written once, before there is a second thread.
unsafe impl<T> Sync for Shared<T> {}
static IMAGE: Shared<Image> = Shared(UnsafeCell::new(Image {
    base: 0,
    phdrs: null(),
    count: 0,
}));

pub fn image() -> Image {
    // SAFETY: see above.
    unsafe { *IMAGE.0.get() }
}

pub fn aux(kind: c_ulong) -> usize {
    // SAFETY: see above.
    unsafe { (*AUXV.0.get()).get(kind as usize).copied().unwrap_or(0) }
}

#[no_mangle]
pub extern "C" fn getauxval(kind: c_ulong) -> c_ulong {
    let known = match kind {
        // An entry that may be 0 as well.
        libc::AT_SECURE | libc::AT_UID | libc::AT_EUID | libc::AT_GID | libc::AT_EGID => true,
        _ => aux(kind) != 0,
    };
    if !known {
        crate::errno::set(libc::ENOENT);
    }
    aux(kind) as c_ulong
}

/// One of the two random words that the kernel has put on the stack.
pub fn random(i: usize) -> u64 {
    let p = aux(libc::AT_RANDOM) as *const u64;
    // SAFETY: the kernel has put 16 bytes there.
    unsafe {
        if p.is_null() {
            &raw const p as u64
        } else {
            p.add(i & 1).read_unaligned()
        }
    }
}

const DT_RELA: usize = 7;
const DT_RELASZ: usize = 8;
const DT_RELRSZ: usize = 35;
const DT_RELR: usize = 36;
const R_X86_64_RELATIVE: usize = 8;

/// Adds the address that the program was loaded at to every pointer in it. Until then no `static` with a pointer in it can be used.
#[inline(always)]
unsafe fn relocate(dynamic: *const [usize; 2], base: usize) {
    if dynamic.is_null() || base == 0 {
        return;
    }
    let (mut rela, mut rela_size, mut relr, mut relr_size) = (0, 0, 0, 0);
    let mut d = dynamic;
    while (*d)[0] != 0 {
        match (*d)[0] {
            DT_RELA => rela = (*d)[1],
            DT_RELASZ => rela_size = (*d)[1],
            DT_RELR => relr = (*d)[1],
            DT_RELRSZ => relr_size = (*d)[1],
            _ => {}
        }
        d = d.add(1);
    }
    let mut r = (base + rela) as *const [usize; 3];
    let end = (base + rela + rela_size) as *const [usize; 3];
    while r < end {
        if (*r)[1] != R_X86_64_RELATIVE {
            crate::arch::trap();
        }
        *((base + (*r)[0]) as *mut usize) = base + (*r)[2];
        r = r.add(1);
    }
    // An address, and after it words with a bit for each of the 63 words that follow.
    let mut r = (base + relr) as *const usize;
    let end = (base + relr + relr_size) as *const usize;
    let mut at = null_mut::<usize>();
    while r < end {
        let entry = *r;
        if entry & 1 == 0 {
            at = (base + entry) as *mut usize;
            *at += base;
            at = at.add(1);
        } else {
            let mut bits = entry >> 1;
            let mut p = at;
            while bits != 0 {
                let skip = bits.trailing_zeros() as usize;
                p = p.add(skip);
                *p += base;
                p = p.add(1);
                bits = bits >> skip >> 1;
            }
            at = at.add(63);
        }
        r = r.add(1);
    }
}

pub unsafe extern "C" fn start(stack: *mut usize, dynamic: *const [usize; 2], base: usize) -> ! {
    // A program that is not position independent has a table in the image as well, and nothing to relocate.
    relocate(dynamic, base);

    let argc = *stack as c_int;
    let argv = stack.add(1).cast::<*mut c_char>();
    let envp = argv.add(argc as usize + 1);
    let mut p = envp;
    while !(*p).is_null() {
        p = p.add(1);
    }
    let mut a = p.add(1).cast::<[usize; 2]>();
    let auxv = &mut *AUXV.0.get();
    while (*a)[0] != 0 {
        if let Some(slot) = auxv.get_mut((*a)[0]) {
            *slot = (*a)[1];
        }
        a = a.add(1);
    }

    let phdrs = aux(libc::AT_PHDR) as *const Elf64_Phdr;
    let count = aux(libc::AT_PHNUM);
    let headers = core::slice::from_raw_parts(phdrs, count);
    let base = headers
        .iter()
        .find(|h| h.p_type == PT_DYNAMIC)
        .map_or(0, |h| (dynamic as usize).wrapping_sub(h.p_vaddr as usize));
    *IMAGE.0.get() = Image { base, phdrs, count };

    crate::thread::start_main(headers.iter().find(|h| h.p_type == PT_TLS), base);
    if let Some(h) = headers.iter().find(|h| h.p_type == PT_GNU_RELRO) {
        // The linker has made it end at the end of a page.
        let from = (base + h.p_vaddr as usize) & !4095;
        let to = (base + h.p_vaddr as usize + h.p_memsz as usize) & !4095;
        sys!(libc::SYS_mprotect, from, to - from, libc::PROT_READ);
    }

    crate::vdso::start();
    crate::env::start(argv, envp);
    if aux(libc::AT_SECURE) != 0 {
        // Whoever has started a program with more rights than their own chooses which descriptors are open.
        for fd in 0..3 {
            if sys!(libc::SYS_fcntl, fd, libc::F_GETFD, 0) == -(libc::EBADF as isize)
                && sys!(
                    libc::SYS_openat,
                    libc::AT_FDCWD,
                    c"/dev/null".as_ptr(),
                    libc::O_RDWR,
                    0
                ) != fd as isize
            {
                crate::arch::trap();
            }
        }
    }

    call_all(
        (&raw const __preinit_array_start).cast(),
        (&raw const __preinit_array_end).cast(),
        argc,
        argv,
        envp,
    );
    call_all(
        (&raw const __init_array_start).cast(),
        (&raw const __init_array_end).cast(),
        argc,
        argv,
        envp,
    );
    exit(main(argc, argv, envp))
}

unsafe fn call_all(
    mut f: *const Main,
    end: *const Main,
    argc: c_int,
    argv: *mut *mut c_char,
    envp: *mut *mut c_char,
) {
    while f < end {
        (*f)(argc, argv, envp);
        f = f.add(1);
    }
}

type AtExit = (unsafe extern "C" fn(*mut c_void), *mut c_void);

struct Exit(UnsafeCell<([Option<AtExit>; 64], usize)>, Lock);
// SAFETY: only used with the lock.
unsafe impl Sync for Exit {}
static AT_EXIT: Exit = Exit(UnsafeCell::new(([None; 64], 0)), Lock::new());

#[no_mangle]
pub unsafe extern "C" fn __cxa_atexit(
    f: unsafe extern "C" fn(*mut c_void),
    arg: *mut c_void,
    _object: *mut c_void,
) -> c_int {
    AT_EXIT.1.lock();
    let all = &mut *AT_EXIT.0.get();
    let r = if let Some(slot) = all.0.get_mut(all.1) {
        *slot = Some((f, arg));
        all.1 += 1;
        0
    } else {
        -1
    };
    AT_EXIT.1.unlock();
    r
}

#[no_mangle]
pub unsafe extern "C" fn atexit(f: unsafe extern "C" fn()) -> c_int {
    unsafe extern "C" fn call(f: *mut c_void) {
        let f: unsafe extern "C" fn() = core::mem::transmute(f);
        f();
    }
    __cxa_atexit(call, f as *mut c_void, null_mut())
}

/// Nothing is ever unloaded.
#[no_mangle]
pub extern "C" fn __cxa_finalize(_object: *mut c_void) {}

#[no_mangle]
pub unsafe extern "C" fn exit(status: c_int) -> ! {
    crate::thread::run_destructors();
    loop {
        // A handler may add another one.
        AT_EXIT.1.lock();
        let all = &mut *AT_EXIT.0.get();
        let next = if all.1 == 0 {
            None
        } else {
            all.1 -= 1;
            all.0[all.1].take()
        };
        AT_EXIT.1.unlock();
        let Some((f, arg)) = next else { break };
        f(arg);
    }
    let first = (&raw const __fini_array_start).cast::<unsafe extern "C" fn()>();
    let mut f = (&raw const __fini_array_end).cast::<unsafe extern "C" fn()>();
    while f > first {
        f = f.sub(1);
        (*f)();
    }
    crate::stdio::flush_all();
    crate::calls::_exit(status)
}
