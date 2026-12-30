//! Memory from the heap. Nothing that a program can reach with a wrong index is trusted: how large a block is and whether it is in use is in memory
//! of its own, and never next to the block. A block that is given back twice, or that never was one, ends the program.
//!
//! Up to 32 KiB a block comes from a span: 64 KiB for blocks of one size, with a bit for each. All spans are in one range of addresses, so the address
//! of a block says which span it is in. Whatever is larger is a mapping, with a page in front that has its size.
//!
//! There is one lock. Programs with many threads that allocate all the time want something else.
use crate::errno::set;
use crate::process::die;
use crate::sync::Lock;
use crate::util::sys;
use core::cell::UnsafeCell;
use core::ffi::{c_int, c_void};
use core::ptr::{null_mut, NonNull};
use libc::{EINVAL, ENOMEM};

const PAGE: usize = 4096;
const SPAN: usize = 1 << 16;
const MAX_SMALL: usize = SPAN / 2;
/// How much can come from spans. Only addresses are reserved, and less of them if there is a limit (`RLIMIT_AS`).
const RANGE: usize = 16 << 30;
/// How much of the range becomes usable at a time, each of which is a system call.
const STEP: usize = 1 << 20;
const CLASSES: usize = 8 + 8 * 4;
/// Empty spans that keep their memory.
const KEEP: usize = 16;

const NONE: u32 = u32::MAX;

/// Up to 128 bytes in steps of 16, then four sizes for each power of two.
#[inline]
fn class_of(size: usize) -> usize {
    if size <= 128 {
        return size.saturating_sub(1) / 16;
    }
    let shift = (size - 1).ilog2();
    8 + (shift as usize - 7) * 4 + (((size - 1) >> (shift - 2)) & 3)
}

#[inline]
fn size_of_class(class: usize) -> usize {
    if class < 8 {
        return (class + 1) * 16;
    }
    let (power, quarter) = ((class - 8) / 4 + 7, (class - 8) % 4);
    (1 << power) + ((quarter + 1) << (power - 2))
}

#[repr(C)]
struct Span {
    /// A bit for each word of `free` that has one.
    words: u64,
    size: u32,
    used: u32,
    /// The spans of the same size that have something free, or the empty ones.
    next: u32,
    previous: u32,
    /// A bit for each block that is free.
    free: [u64; SPAN / 16 / 64],
}

struct Heap {
    base: *mut u8,
    spans: *mut Span,
    /// Spans: in the range, usable, used once.
    limit: usize,
    ready: usize,
    count: usize,
    partial: [u32; CLASSES],
    /// Empty spans with memory in them, and without.
    warm: u32,
    warm_count: usize,
    cold: u32,
    used: usize,
    mapped: usize,
    mappings: usize,
    cookie: u64,
    /// Mappings that were given back, because a program that needs a buffer needs one again soon.
    recent: [*mut Large; 4],
}

/// The page in front of a mapping.
#[repr(C)]
struct Large {
    check: u64,
    /// Where the mapping begins, how long it is, and what of it belongs to the caller.
    map: *mut u8,
    map_len: usize,
    len: usize,
}

struct Global(UnsafeCell<Heap>, Lock);
// SAFETY: with() takes the lock.
unsafe impl Sync for Global {}

static HEAP: Global = Global(
    UnsafeCell::new(Heap {
        base: null_mut(),
        spans: null_mut(),
        limit: 0,
        ready: 0,
        count: 0,
        partial: [NONE; CLASSES],
        warm: NONE,
        warm_count: 0,
        cold: NONE,
        used: 0,
        mapped: 0,
        mappings: 0,
        cookie: 0,
        recent: [null_mut(); 4],
    }),
    Lock::new(),
);

#[inline]
fn with<T>(f: impl FnOnce(&mut Heap) -> T) -> T {
    let alone = crate::thread::count() <= 1;
    if !alone {
        HEAP.1.lock();
    }
    // SAFETY: there is no other thread, or this one has the lock, and `f` never calls back.
    let r = f(unsafe { &mut *HEAP.0.get() });
    if !alone {
        HEAP.1.unlock();
    }
    r
}

/// Around fork(): no other thread may be in here, since there is none in the child that could leave.
pub fn lock_for_fork() {
    HEAP.1.lock();
}

pub fn unlock_after_fork() {
    HEAP.1.unlock();
}

#[cold]
fn corrupt(what: &str) -> ! {
    let mut line = crate::util::Line::new();
    line.push(what.as_bytes());
    line.push(b"\n");
    line.write_to(2);
    die()
}

unsafe fn map(len: usize, prot: c_int) -> *mut u8 {
    let r = sys!(
        libc::SYS_mmap,
        0,
        len,
        prot,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
        -1_i32,
        0
    );
    if r < 0 && r > -4096 {
        null_mut()
    } else {
        r as *mut u8
    }
}

unsafe fn unmap(p: *mut u8, len: usize) {
    if len > 0 {
        sys!(libc::SYS_munmap, p, len);
    }
}

/// `p` is at the beginning of a page.
fn header(p: *mut u8) -> *mut Large {
    p.cast::<c_void>().cast()
}

impl Heap {
    /// The spans and what is known about them, with a page without access between the two.
    #[cold]
    unsafe fn reserve(&mut self) -> bool {
        let mut range = RANGE;
        while range >= STEP {
            let about = (range / SPAN * size_of::<Span>()).next_multiple_of(PAGE);
            let p = map(about + PAGE + range + SPAN, libc::PROT_NONE);
            if !p.is_null() {
                self.spans = p.cast();
                self.base = p
                    .add(about + PAGE)
                    .add(p.add(about + PAGE).align_offset(SPAN));
                self.limit = range / SPAN;
                return true;
            }
            range /= 2;
        }
        false
    }

    #[inline]
    unsafe fn span(&mut self, i: u32) -> &mut Span {
        &mut *self.spans.add(i as usize)
    }

    unsafe fn unlink(&mut self, class: usize, i: u32) {
        let (next, previous) = (self.span(i).next, self.span(i).previous);
        if next != NONE {
            self.span(next).previous = previous;
        }
        if previous == NONE {
            self.partial[class] = next;
        } else {
            self.span(previous).next = next;
        }
    }

    unsafe fn link(&mut self, class: usize, i: u32) {
        let first = self.partial[class];
        if first != NONE {
            self.span(first).previous = i;
        }
        let s = self.span(i);
        s.next = first;
        s.previous = NONE;
        self.partial[class] = i;
    }

    #[cold]
    unsafe fn new_span(&mut self, class: usize) -> Option<u32> {
        let i = if self.warm != NONE {
            let i = self.warm;
            self.warm = self.span(i).next;
            self.warm_count -= 1;
            i
        } else if self.cold != NONE {
            let i = self.cold;
            self.cold = self.span(i).next;
            i
        } else {
            if self.base.is_null() && !self.reserve() {
                return None;
            }
            if self.count == self.ready {
                if self.ready == self.limit {
                    return None;
                }
                let rw = libc::PROT_READ | libc::PROT_WRITE;
                let about = |spans: usize| (spans * size_of::<Span>()).next_multiple_of(PAGE);
                let now = (self.ready + STEP / SPAN).min(self.limit);
                if sys!(
                    libc::SYS_mprotect,
                    self.base.add(self.ready * SPAN),
                    (now - self.ready) * SPAN,
                    rw
                ) != 0
                    || sys!(
                        libc::SYS_mprotect,
                        self.spans.cast::<u8>().add(about(self.ready)),
                        about(now) - about(self.ready),
                        rw
                    ) != 0
                {
                    return None;
                }
                self.ready = now;
            }
            self.count += 1;
            (self.count - 1) as u32
        };
        let size = size_of_class(class);
        let blocks = SPAN / size;
        let s = self.span(i);
        s.size = size as u32;
        s.used = 0;
        s.words = 0;
        for (w, word) in s.free.iter_mut().enumerate() {
            let n = blocks.saturating_sub(w * 64).min(64);
            *word = if n == 64 { !0 } else { (1 << n) - 1 };
            s.words |= u64::from(n > 0) << w;
        }
        self.link(class, i);
        Some(i)
    }

    #[inline]
    unsafe fn allocate(&mut self, size: usize) -> *mut u8 {
        let class = class_of(size);
        let mut i = self.partial[class];
        if i == NONE {
            let Some(new) = self.new_span(class) else {
                return null_mut();
            };
            i = new;
        }
        let s = self.span(i);
        let word = s.words.trailing_zeros() as usize & 63;
        let bit = s.free[word].trailing_zeros() as usize;
        s.free[word] &= s.free[word] - 1;
        s.used += 1;
        let size = s.size as usize;
        if s.free[word] == 0 {
            s.words &= s.words - 1;
            if s.words == 0 {
                self.unlink(class, i);
            }
        }
        self.used += size;
        self.base.add(i as usize * SPAN + (word * 64 + bit) * size)
    }

    /// The span of a block, its number in it, and what size it has. The block must be in use.
    #[inline]
    unsafe fn find(&mut self, p: *mut u8) -> Option<(u32, usize, usize)> {
        let at = (p as usize).wrapping_sub(self.base as usize);
        if self.base.is_null() || at >= self.limit * SPAN {
            return None;
        }
        let i = at / SPAN;
        if i >= self.count {
            corrupt("libc: this is no block of memory that is in use");
        }
        let size = self.span(i as u32).size;
        let offset = (at % SPAN) as u32;
        if size == 0 || !offset.is_multiple_of(size) || offset + size > SPAN as u32 {
            corrupt("libc: this is no block of memory that is in use");
        }
        let block = (offset / size) as usize;
        if self.span(i as u32).free[block / 64] & (1 << (block % 64)) != 0 {
            corrupt("libc: a block of memory was given back twice");
        }
        Some((i as u32, block, size as usize))
    }

    #[inline]
    unsafe fn release(&mut self, i: u32, block: usize, size: usize) {
        self.used -= size;
        let s = self.span(i);
        let full = s.words == 0;
        s.free[block / 64] |= 1 << (block % 64);
        s.words |= 1 << (block / 64);
        s.used -= 1;
        let empty = s.used == 0;
        if full {
            self.link(class_of(size), i);
        }
        // One of each size may stay empty, or a program that needs one block at a time would do all of this for each.
        if empty && (self.span(i).next != NONE || self.span(i).previous != NONE) {
            self.unlink(class_of(size), i);
            self.span(i).size = 0;
            if self.warm_count < KEEP {
                self.span(i).next = self.warm;
                self.warm = i;
                self.warm_count += 1;
            } else {
                self.cool(i);
            }
        }
    }

    unsafe fn cool(&mut self, i: u32) {
        sys!(
            libc::SYS_madvise,
            self.base.add(i as usize * SPAN),
            SPAN,
            libc::MADV_DONTNEED
        );
        self.span(i).next = self.cold;
        self.cold = i;
    }

    fn check(&mut self, l: *mut Large) -> u64 {
        if self.cookie == 0 {
            self.cookie = crate::start::random(0) | 1;
        }
        self.cookie ^ (l as u64).rotate_left(17)
    }

    /// Room for `len` bytes at a multiple of `align`, and whether they are zero.
    unsafe fn map_large(&mut self, len: usize, align: usize) -> (*mut u8, bool) {
        let Some(need) = len
            .checked_next_multiple_of(PAGE)
            .and_then(|n| n.checked_add(PAGE))
        else {
            return (null_mut(), false);
        };
        if align <= PAGE {
            for r in &mut self.recent {
                if !r.is_null() && (need..=need * 2).contains(&(**r).map_len) {
                    let l = core::mem::replace(r, null_mut());
                    (*l).len = len;
                    (*l).check = self.check(l);
                    self.mapped += (*l).map_len;
                    self.mappings += 1;
                    return (l.cast::<u8>().add(PAGE), false);
                }
            }
        }
        let extra = if align <= PAGE { 0 } else { align };
        let Some(total) = need.checked_add(extra) else {
            return (null_mut(), false);
        };
        let mut p = map(total, libc::PROT_READ | libc::PROT_WRITE);
        if p.is_null() {
            return (p, false);
        }
        if extra > 0 {
            let skip = p.add(PAGE).align_offset(align);
            unmap(p, skip);
            unmap(p.add(skip + need), extra - skip);
            p = p.add(skip);
        }
        let l = header(p);
        *l = Large {
            check: self.check(l),
            map: p,
            map_len: need,
            len,
        };
        self.mapped += need;
        self.mappings += 1;
        (p.add(PAGE), true)
    }

    unsafe fn large(&mut self, p: *mut u8) -> *mut Large {
        if !(p as usize).is_multiple_of(PAGE) {
            corrupt("libc: this is no block of memory that is in use");
        }
        let l = header(p.sub(PAGE));
        if (*l).check != self.check(l) || (*l).map != l.cast() {
            corrupt("libc: this is no block of memory that is in use");
        }
        l
    }

    unsafe fn unmap_large(&mut self, p: *mut u8) {
        let l = self.large(p);
        (*l).check = 0;
        self.mapped -= (*l).map_len;
        self.mappings -= 1;
        if (*l).map_len <= 1 << 20 {
            if let Some(r) = self.recent.iter_mut().find(|r| r.is_null()) {
                *r = l;
                return;
            }
        }
        unmap(l.cast(), (*l).map_len);
    }

    unsafe fn get(&mut self, size: usize, align: usize) -> (*mut u8, bool) {
        // Blocks of a power of two are at multiples of it, and all of them at multiples of 16.
        let size = if align <= 16 {
            size
        } else {
            size.max(align)
                .checked_next_power_of_two()
                .unwrap_or(usize::MAX)
        };
        if size <= MAX_SMALL {
            (self.allocate(size.max(1)), false)
        } else {
            self.map_large(size, align)
        }
    }

    /// Gives back everything that no block is in.
    unsafe fn trim(&mut self) -> bool {
        let mut any = false;
        for r in &mut self.recent {
            if !r.is_null() {
                unmap(r.cast(), (**r).map_len);
                *r = null_mut();
                any = true;
            }
        }
        while self.warm != NONE {
            let i = self.warm;
            self.warm = self.span(i).next;
            self.cool(i);
            any = true;
        }
        self.warm_count = 0;
        any
    }
}

#[cold]
fn no_memory() -> *mut c_void {
    set(ENOMEM);
    null_mut()
}

#[no_mangle]
pub unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
    let (p, _) = with(|h| h.get(size, 1));
    if p.is_null() {
        return no_memory();
    }
    p.cast()
}

#[no_mangle]
pub unsafe extern "C" fn calloc(n: usize, size: usize) -> *mut c_void {
    let Some(size) = n.checked_mul(size) else {
        return no_memory();
    };
    let (p, zero) = with(|h| h.get(size, 1));
    if p.is_null() {
        return no_memory();
    }
    if !zero {
        crate::mem::memset(p.cast(), 0, size);
    }
    p.cast()
}

/// `errno` stays as it is, on which cleaning up after an error relies.
#[no_mangle]
pub unsafe extern "C" fn free(p: *mut c_void) {
    if p.is_null() {
        return;
    }
    let p = p.cast::<u8>();
    with(|h| match h.find(p) {
        Some((i, block, size)) => h.release(i, block, size),
        None => h.unmap_large(p),
    });
}

#[no_mangle]
pub unsafe extern "C" fn realloc(old: *mut c_void, size: usize) -> *mut c_void {
    if old.is_null() {
        return malloc(size);
    }
    if size == 0 {
        free(old);
        return null_mut();
    }
    let p = old.cast::<u8>();
    let has = with(|h| {
        if let Some((_, _, has)) = h.find(p) {
            // Not into one that is much too large, or a long list of short strings would keep what it had at first.
            return if size <= has && size > has / 2 {
                Err(old)
            } else {
                Ok(has)
            };
        }
        let l = h.large(p);
        if size <= MAX_SMALL {
            return Ok((*l).len);
        }
        let Some(need) = size
            .checked_next_multiple_of(PAGE)
            .and_then(|n| n.checked_add(PAGE))
        else {
            return Err(null_mut());
        };
        if need != (*l).map_len {
            let was = (*l).map_len;
            let r = sys!(libc::SYS_mremap, l, was, need, libc::MREMAP_MAYMOVE);
            if r < 0 && r > -4096 {
                return Err(null_mut());
            }
            let l = r as *mut Large;
            *l = Large {
                check: h.check(l),
                map: l.cast(),
                map_len: need,
                len: size,
            };
            h.mapped = h.mapped - was + need;
            return Err(l.cast::<u8>().add(PAGE).cast());
        }
        (*l).len = size;
        Err(old)
    });
    match has {
        Err(p) if p.is_null() => no_memory(),
        Err(p) => p,
        Ok(has) => {
            let new = malloc(size);
            if !new.is_null() {
                crate::mem::memcpy(new, old, has.min(size));
                free(old);
            }
            new
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn reallocarray(p: *mut c_void, n: usize, size: usize) -> *mut c_void {
    match n.checked_mul(size) {
        Some(size) => realloc(p, size),
        None => no_memory(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn posix_memalign(out: *mut *mut c_void, align: usize, size: usize) -> c_int {
    if !align.is_power_of_two() || !align.is_multiple_of(size_of::<usize>()) {
        return EINVAL;
    }
    let (p, _) = with(|h| h.get(size, align));
    match NonNull::new(p) {
        Some(p) => {
            *out = p.as_ptr().cast();
            0
        }
        None => ENOMEM,
    }
}

#[no_mangle]
pub unsafe extern "C" fn aligned_alloc(align: usize, size: usize) -> *mut c_void {
    let mut p = null_mut();
    match posix_memalign(&raw mut p, align.max(size_of::<usize>()), size) {
        0 => p,
        e => {
            set(e);
            null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn memalign(align: usize, size: usize) -> *mut c_void {
    aligned_alloc(align, size)
}

#[no_mangle]
pub unsafe extern "C" fn malloc_usable_size(p: *mut c_void) -> usize {
    if p.is_null() {
        return 0;
    }
    let p = p.cast::<u8>();
    with(|h| match h.find(p) {
        Some((_, _, size)) => size,
        None => {
            let l = h.large(p);
            (*l).map_len - PAGE
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn malloc_trim(_keep: usize) -> c_int {
    c_int::from(with(|h| h.trim()))
}

/// Bytes in spans, bytes of blocks in use, number of mappings, bytes in them.
pub fn statistics() -> (usize, usize, usize, usize) {
    with(|h| (h.count * SPAN, h.used, h.mappings, h.mapped))
}

#[no_mangle]
pub unsafe extern "C" fn mallinfo2() -> libc::mallinfo2 {
    let (arena, used, mappings, mapped) = statistics();
    let mut m: libc::mallinfo2 = core::mem::zeroed();
    m.arena = arena;
    m.uordblks = used;
    m.fordblks = arena - used;
    m.hblks = mappings;
    m.hblkhd = mapped;
    m
}

#[no_mangle]
pub unsafe extern "C" fn mallopt(_what: c_int, _value: c_int) -> c_int {
    1
}
