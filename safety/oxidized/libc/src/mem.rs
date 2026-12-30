//! Memory and strings. What compiled code calls all the time is written with SSE2, which every x86-64 has.
use core::arch::x86_64::{
    __m128i, _mm_cmpeq_epi8, _mm_load_si128, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128,
    _mm_set1_epi8, _mm_setzero_si128, _mm_storeu_si128,
};
use core::ffi::{c_char, c_int, c_void};
use core::ptr::null_mut;

/// From this size on the processor's own way of copying is the fastest. It needs a while to start.
const REP: usize = 2048;

type V = __m128i;

#[inline(always)]
unsafe fn load<T: Copy>(p: *const u8) -> T {
    p.cast::<T>().read_unaligned()
}

#[inline(always)]
unsafe fn store<T>(p: *mut u8, v: T) {
    p.cast::<T>().write_unaligned(v);
}

#[inline(always)]
unsafe fn lv(p: *const u8) -> V {
    _mm_loadu_si128(p.cast())
}

#[inline(always)]
unsafe fn sv(p: *mut u8, v: V) {
    _mm_storeu_si128(p.cast(), v);
}

/// Up to 128 bytes. Everything is read before anything is written, so the two may overlap.
#[inline(always)]
unsafe fn copy_small(d: *mut u8, s: *const u8, n: usize) {
    /// The first and the last bytes, which are the same ones in between if there are few.
    #[inline(always)]
    unsafe fn ends<T: Copy>(d: *mut u8, s: *const u8, n: usize) {
        let (a, b): (T, T) = (load(s), load(s.add(n - size_of::<T>())));
        store(d, a);
        store(d.add(n - size_of::<T>()), b);
    }
    if n > 64 {
        let (a, b, c, e) = (lv(s), lv(s.add(16)), lv(s.add(32)), lv(s.add(48)));
        let (w, x, y, z) = (
            lv(s.add(n - 64)),
            lv(s.add(n - 48)),
            lv(s.add(n - 32)),
            lv(s.add(n - 16)),
        );
        sv(d, a);
        sv(d.add(16), b);
        sv(d.add(32), c);
        sv(d.add(48), e);
        sv(d.add(n - 64), w);
        sv(d.add(n - 48), x);
        sv(d.add(n - 32), y);
        sv(d.add(n - 16), z);
    } else if n > 32 {
        let (a, b) = (lv(s), lv(s.add(16)));
        let (y, z) = (lv(s.add(n - 32)), lv(s.add(n - 16)));
        sv(d, a);
        sv(d.add(16), b);
        sv(d.add(n - 32), y);
        sv(d.add(n - 16), z);
    } else if n >= 16 {
        ends::<V>(d, s, n);
    } else if n >= 8 {
        ends::<u64>(d, s, n);
    } else if n >= 4 {
        ends::<u32>(d, s, n);
    } else if n >= 2 {
        ends::<u16>(d, s, n);
    } else if n == 1 {
        *d = *s;
    }
}

#[inline(always)]
unsafe fn copy_forward(d: *mut u8, s: *const u8, n: usize) {
    let (w, x, y, z) = (
        lv(s.add(n - 64)),
        lv(s.add(n - 48)),
        lv(s.add(n - 32)),
        lv(s.add(n - 16)),
    );
    let mut i = 0;
    while i < n - 64 {
        let (a, b, c, e) = (
            lv(s.add(i)),
            lv(s.add(i + 16)),
            lv(s.add(i + 32)),
            lv(s.add(i + 48)),
        );
        sv(d.add(i), a);
        sv(d.add(i + 16), b);
        sv(d.add(i + 32), c);
        sv(d.add(i + 48), e);
        i += 64;
    }
    sv(d.add(n - 64), w);
    sv(d.add(n - 48), x);
    sv(d.add(n - 32), y);
    sv(d.add(n - 16), z);
}

#[inline(always)]
unsafe fn copy_backward(d: *mut u8, s: *const u8, n: usize) {
    let (w, x, y, z) = (lv(s), lv(s.add(16)), lv(s.add(32)), lv(s.add(48)));
    let mut i = n;
    while i > 64 {
        let (a, b, c, e) = (
            lv(s.add(i - 16)),
            lv(s.add(i - 32)),
            lv(s.add(i - 48)),
            lv(s.add(i - 64)),
        );
        sv(d.add(i - 16), a);
        sv(d.add(i - 32), b);
        sv(d.add(i - 48), c);
        sv(d.add(i - 64), e);
        i -= 64;
    }
    sv(d, w);
    sv(d.add(16), x);
    sv(d.add(32), y);
    sv(d.add(48), z);
}

#[no_mangle]
pub unsafe extern "C" fn memcpy(d: *mut c_void, s: *const c_void, n: usize) -> *mut c_void {
    if n <= 128 {
        copy_small(d.cast(), s.cast(), n);
    } else if n < REP {
        copy_forward(d.cast(), s.cast(), n);
    } else {
        core::arch::asm!("rep movsb", inout("rcx") n => _, inout("rdi") d => _, inout("rsi") s => _, options(nostack, preserves_flags));
    }
    d
}

#[no_mangle]
pub unsafe extern "C" fn memmove(d: *mut c_void, s: *const c_void, n: usize) -> *mut c_void {
    if n <= 128 {
        copy_small(d.cast(), s.cast(), n);
    } else if (d as usize).wrapping_sub(s as usize) >= n {
        // The destination does not begin inside of the source. It may be a few bytes before it, for which `rep movsb` is slow.
        if n < REP || (s as usize).wrapping_sub(d as usize) < n {
            copy_forward(d.cast(), s.cast(), n);
        } else {
            memcpy(d, s, n);
        }
    } else if d.cast_const() != s {
        copy_backward(d.cast(), s.cast(), n);
    }
    d
}

#[no_mangle]
pub unsafe extern "C" fn mempcpy(d: *mut c_void, s: *const c_void, n: usize) -> *mut c_void {
    memcpy(d, s, n).add(n)
}

#[no_mangle]
pub unsafe extern "C" fn memset(d: *mut c_void, c: c_int, n: usize) -> *mut c_void {
    let p = d.cast::<u8>();
    let word = u64::from(c as u8) * 0x0101_0101_0101_0101;
    if n >= REP {
        core::arch::asm!("rep stosb", inout("rcx") n => _, inout("rdi") d => _, in("al") c as u8, options(nostack, preserves_flags));
    } else if n >= 16 {
        let v = _mm_set1_epi8(c as i8);
        let mut i = 0;
        while i < n - 16 {
            sv(p.add(i), v);
            i += 16;
        }
        sv(p.add(n - 16), v);
    } else if n >= 8 {
        store(p, word);
        store(p.add(n - 8), word);
    } else if n >= 4 {
        store(p, word as u32);
        store(p.add(n - 4), word as u32);
    } else if n >= 2 {
        store(p, word as u16);
        store(p.add(n - 2), word as u16);
    } else if n == 1 {
        *p = c as u8;
    }
    d
}

/// A write that the compiler must not leave out, even if nobody reads the memory again.
#[no_mangle]
pub unsafe extern "C" fn explicit_bzero(d: *mut c_void, n: usize) {
    memset(d, 0, n);
    core::arch::asm!("/* {} */", in(reg) d, options(nostack, preserves_flags));
}

#[no_mangle]
pub unsafe extern "C" fn bzero(d: *mut c_void, n: usize) {
    memset(d, 0, n);
}

#[no_mangle]
pub unsafe extern "C" fn memcmp(a: *const c_void, b: *const c_void, n: usize) -> c_int {
    let (a, b) = (a.cast::<u8>(), b.cast::<u8>());
    #[inline(always)]
    unsafe fn word(a: *const u8, b: *const u8) -> c_int {
        let (x, y) = (u64::from_be(load(a)), u64::from_be(load(b)));
        c_int::from(x > y) - c_int::from(x < y)
    }
    if n >= 16 {
        let mut i = 0;
        loop {
            // The last step may look at some bytes again, which were equal.
            let at = i.min(n - 16);
            let equal = _mm_movemask_epi8(_mm_cmpeq_epi8(lv(a.add(at)), lv(b.add(at))));
            if equal != 0xffff {
                let k = at + (!equal).trailing_zeros() as usize;
                return c_int::from(*a.add(k)) - c_int::from(*b.add(k));
            }
            i += 16;
            if i >= n {
                return 0;
            }
        }
    }
    if n >= 8 {
        let r = word(a, b);
        return if r == 0 {
            word(a.add(n - 8), b.add(n - 8))
        } else {
            r
        };
    }
    let mut i = 0;
    while i < n {
        let r = c_int::from(*a.add(i)) - c_int::from(*b.add(i));
        if r != 0 {
            return r;
        }
        i += 1;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn bcmp(a: *const c_void, b: *const c_void, n: usize) -> c_int {
    memcmp(a, b, n)
}

#[no_mangle]
pub unsafe extern "C" fn memchr(s: *const c_void, c: c_int, n: usize) -> *mut c_void {
    let s = s.cast::<u8>();
    let v = _mm_set1_epi8(c as i8);
    let mut i = 0;
    while n - i >= 16 {
        let m = _mm_movemask_epi8(_mm_cmpeq_epi8(lv(s.add(i)), v));
        if m != 0 {
            return s.add(i + m.trailing_zeros() as usize).cast_mut().cast();
        }
        i += 16;
    }
    while i < n {
        if *s.add(i) == c as u8 {
            return s.add(i).cast_mut().cast();
        }
        i += 1;
    }
    null_mut()
}

#[no_mangle]
pub unsafe extern "C" fn memrchr(s: *const c_void, c: c_int, n: usize) -> *mut c_void {
    let s = s.cast::<u8>();
    let mut i = n;
    while i > 0 {
        i -= 1;
        if *s.add(i) == c as u8 {
            return s.add(i).cast_mut().cast();
        }
    }
    null_mut()
}

/// Reads whole blocks of 16 bytes at multiples of 16, and so never from a page that the string is not on.
#[inline(always)]
unsafe fn find_or_end(s: *const u8, c: u8) -> *const u8 {
    let (v, zero) = (_mm_set1_epi8(c as i8), _mm_setzero_si128());
    let skip = s as usize & 15;
    let mut p = s.sub(skip);
    let mut mask = !0_u32 << skip;
    loop {
        let block = _mm_load_si128(p.cast());
        let hit = _mm_movemask_epi8(_mm_or_si128(
            _mm_cmpeq_epi8(block, zero),
            _mm_cmpeq_epi8(block, v),
        )) as u32
            & mask;
        if hit != 0 {
            return p.add(hit.trailing_zeros() as usize);
        }
        mask = !0;
        p = p.add(16);
    }
}

#[no_mangle]
pub unsafe extern "C" fn strlen(s: *const c_char) -> usize {
    find_or_end(s.cast(), 0) as usize - s as usize
}

#[no_mangle]
pub unsafe extern "C" fn strnlen(s: *const c_char, n: usize) -> usize {
    let p = memchr(s.cast(), 0, n);
    if p.is_null() {
        n
    } else {
        p as usize - s as usize
    }
}

#[no_mangle]
pub unsafe extern "C" fn strchrnul(s: *const c_char, c: c_int) -> *mut c_char {
    find_or_end(s.cast(), c as u8).cast_mut().cast()
}

#[no_mangle]
pub unsafe extern "C" fn strchr(s: *const c_char, c: c_int) -> *mut c_char {
    let p = strchrnul(s, c);
    if *p == c as c_char {
        p
    } else {
        null_mut()
    }
}

#[no_mangle]
pub unsafe extern "C" fn strrchr(s: *const c_char, c: c_int) -> *mut c_char {
    memrchr(s.cast(), c, strlen(s) + 1).cast()
}

#[no_mangle]
pub unsafe extern "C" fn strncmp(a: *const c_char, b: *const c_char, n: usize) -> c_int {
    let mut i = 0;
    while i < n {
        let (x, y) = (*a.add(i) as u8, *b.add(i) as u8);
        if x != y || x == 0 {
            return c_int::from(x) - c_int::from(y);
        }
        i += 1;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn strcmp(a: *const c_char, b: *const c_char) -> c_int {
    strncmp(a, b, usize::MAX)
}

#[no_mangle]
pub unsafe extern "C" fn strcasecmp(a: *const c_char, b: *const c_char) -> c_int {
    strncasecmp(a, b, usize::MAX)
}

#[no_mangle]
pub unsafe extern "C" fn strncasecmp(a: *const c_char, b: *const c_char, n: usize) -> c_int {
    let mut i = 0;
    while i < n {
        let (x, y) = (
            (*a.add(i) as u8).to_ascii_lowercase(),
            (*b.add(i) as u8).to_ascii_lowercase(),
        );
        if x != y || x == 0 {
            return c_int::from(x) - c_int::from(y);
        }
        i += 1;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn strstr(s: *const c_char, what: *const c_char) -> *mut c_char {
    memmem(s.cast(), strlen(s), what.cast(), strlen(what)).cast()
}

#[no_mangle]
pub unsafe extern "C" fn memmem(
    s: *const c_void,
    n: usize,
    what: *const c_void,
    m: usize,
) -> *mut c_void {
    let mut at = s;
    if m == 0 {
        return s.cast_mut();
    }
    while (at as usize - s as usize) + m <= n {
        let left = n - m - (at as usize - s as usize) + 1;
        let p = memchr(at, c_int::from(*what.cast::<u8>()), left);
        if p.is_null() || memcmp(p, what, m) == 0 {
            return p;
        }
        at = p.add(1);
    }
    null_mut()
}

#[no_mangle]
pub unsafe extern "C" fn strcpy(d: *mut c_char, s: *const c_char) -> *mut c_char {
    memcpy(d.cast(), s.cast(), strlen(s) + 1).cast()
}

#[no_mangle]
pub unsafe extern "C" fn stpcpy(d: *mut c_char, s: *const c_char) -> *mut c_char {
    let n = strlen(s);
    memcpy(d.cast(), s.cast(), n + 1);
    d.add(n)
}

#[no_mangle]
pub unsafe extern "C" fn strncpy(d: *mut c_char, s: *const c_char, n: usize) -> *mut c_char {
    let k = strnlen(s, n);
    memcpy(d.cast(), s.cast(), k);
    memset(d.add(k).cast(), 0, n - k);
    d
}

#[no_mangle]
pub unsafe extern "C" fn strcat(d: *mut c_char, s: *const c_char) -> *mut c_char {
    strcpy(d.add(strlen(d)), s);
    d
}

#[no_mangle]
pub unsafe extern "C" fn strndup(s: *const c_char, n: usize) -> *mut c_char {
    let k = strnlen(s, n);
    let p = crate::malloc::malloc(k + 1).cast::<c_char>();
    if !p.is_null() {
        memcpy(p.cast(), s.cast(), k);
        *p.add(k) = 0;
    }
    p
}

#[no_mangle]
pub unsafe extern "C" fn strdup(s: *const c_char) -> *mut c_char {
    strndup(s, usize::MAX >> 1)
}

unsafe fn span(s: *const c_char, set: *const c_char, inside: bool) -> usize {
    let mut table = [false; 256];
    let mut p = set.cast::<u8>();
    while *p != 0 {
        table[usize::from(*p)] = true;
        p = p.add(1);
    }
    let mut n = 0;
    while *s.add(n) != 0 && table[usize::from(*s.add(n) as u8)] == inside {
        n += 1;
    }
    n
}

#[no_mangle]
pub unsafe extern "C" fn strspn(s: *const c_char, set: *const c_char) -> usize {
    span(s, set, true)
}

#[no_mangle]
pub unsafe extern "C" fn strcspn(s: *const c_char, set: *const c_char) -> usize {
    span(s, set, false)
}
