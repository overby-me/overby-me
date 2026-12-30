use crate::errno::set;
use core::ffi::{c_char, c_double, c_float, c_int, c_long, c_longlong, c_ulong, c_ulonglong};
use libc::{EINVAL, ERANGE};

unsafe fn at(s: *const c_char, i: usize) -> u8 {
    *s.add(i) as u8
}

fn is_space(c: u8) -> bool {
    c == b' ' || (9..=13).contains(&c)
}

unsafe fn finish(s: *const c_char, end: *mut *mut c_char, used: usize) {
    if !end.is_null() {
        *end = s.add(used).cast_mut();
    }
}

/// The number, its sign, whether it was too large, and how long it is: 0 if there is none.
unsafe fn integer(s: *const c_char, base: c_int) -> (u64, bool, bool, usize) {
    let mut i = 0;
    while is_space(at(s, i)) {
        i += 1;
    }
    let negative = at(s, i) == b'-';
    if negative || at(s, i) == b'+' {
        i += 1;
    }
    let digit = |i: usize, base: u32| char::from(at(s, i)).to_digit(36).filter(|d| *d < base);
    let mut base = base as u32;
    if (base == 0 || base == 16)
        && at(s, i) == b'0'
        && at(s, i + 1) | 0x20 == b'x'
        && digit(i + 2, 16).is_some()
    {
        (base, i) = (16, i + 2);
    } else if base == 0 {
        base = if at(s, i) == b'0' { 8 } else { 10 };
    }
    let first = i;
    let (mut n, mut over) = (0_u64, false);
    while let Some(d) = digit(i, base) {
        match n
            .checked_mul(u64::from(base))
            .and_then(|n| n.checked_add(u64::from(d)))
        {
            Some(v) => n = v,
            None => over = true,
        }
        i += 1;
    }
    (n, negative, over, if i == first { 0 } else { i })
}

#[no_mangle]
pub unsafe extern "C" fn strtol(s: *const c_char, end: *mut *mut c_char, base: c_int) -> c_long {
    if base != 0 && !(2..=36).contains(&base) {
        set(EINVAL);
        return 0;
    }
    let (n, negative, over, used) = integer(s, base);
    finish(s, end, used);
    let limit = i64::MAX as u64 + u64::from(negative);
    if over || n > limit {
        set(ERANGE);
        return if negative { i64::MIN } else { i64::MAX };
    }
    if negative {
        (n as i64).wrapping_neg()
    } else {
        n as i64
    }
}

#[no_mangle]
pub unsafe extern "C" fn strtoul(s: *const c_char, end: *mut *mut c_char, base: c_int) -> c_ulong {
    if base != 0 && !(2..=36).contains(&base) {
        set(EINVAL);
        return 0;
    }
    let (n, negative, over, used) = integer(s, base);
    finish(s, end, used);
    if over {
        set(ERANGE);
        return u64::MAX;
    }
    if negative {
        n.wrapping_neg()
    } else {
        n
    }
}

#[no_mangle]
pub unsafe extern "C" fn strtoll(
    s: *const c_char,
    end: *mut *mut c_char,
    base: c_int,
) -> c_longlong {
    strtol(s, end, base)
}

#[no_mangle]
pub unsafe extern "C" fn strtoull(
    s: *const c_char,
    end: *mut *mut c_char,
    base: c_int,
) -> c_ulonglong {
    strtoul(s, end, base)
}

/// The names that newer headers give the same functions.
#[no_mangle]
pub unsafe extern "C" fn __isoc23_strtol(
    s: *const c_char,
    end: *mut *mut c_char,
    base: c_int,
) -> c_long {
    strtol(s, end, base)
}

#[no_mangle]
pub unsafe extern "C" fn __isoc23_strtoul(
    s: *const c_char,
    end: *mut *mut c_char,
    base: c_int,
) -> c_ulong {
    strtoul(s, end, base)
}

#[no_mangle]
pub unsafe extern "C" fn atoi(s: *const c_char) -> c_int {
    strtol(s, core::ptr::null_mut(), 10) as c_int
}

/// `0x1.8p3`: more than 64 bits of digits are cut off, which rounds down where glibc rounds to the nearest.
unsafe fn hexadecimal(s: *const c_char, mut i: usize) -> Option<(f64, usize)> {
    let (mut m, mut exponent, mut point, mut any) = (0_u64, 0_i32, false, false);
    loop {
        let c = at(s, i);
        if c == b'.' && !point {
            point = true;
        } else if let Some(d) = char::from(c).to_digit(16) {
            any = true;
            if m >> 60 == 0 {
                m = m << 4 | u64::from(d);
                exponent -= if point { 4 } else { 0 };
            } else {
                exponent = exponent.saturating_add(if point { 0 } else { 4 });
            }
        } else {
            break;
        }
        i += 1;
    }
    if !any {
        return None;
    }
    if at(s, i) | 0x20 == b'p' {
        let sign = matches!(at(s, i + 1), b'+' | b'-');
        let first = i + 1 + usize::from(sign);
        let mut k = first;
        let mut e = 0_i32;
        while at(s, k).is_ascii_digit() {
            e = e
                .saturating_mul(10)
                .saturating_add(i32::from(at(s, k) - b'0'));
            k += 1;
        }
        if k > first {
            exponent = exponent.saturating_add(if at(s, i + 1) == b'-' { -e } else { e });
            i = k;
        }
    }
    Some((libm::ldexp(m as f64, exponent), i))
}

unsafe fn float<T>(
    s: *const c_char,
    end: *mut *mut c_char,
    parse: fn(&str) -> Option<T>,
    from: fn(f64) -> T,
    infinite: fn(&T) -> bool,
) -> T {
    let mut i = 0;
    while is_space(at(s, i)) {
        i += 1;
    }
    let first = i;
    let negative = at(s, i) == b'-';
    if negative || at(s, i) == b'+' {
        i += 1;
    }
    let word = |i: usize, w: &[u8]| {
        (0..w.len()).all(|k| (0..k).all(|j| at(s, i + j) != 0) && at(s, i + k) | 0x20 == w[k])
    };
    let sign = if negative { -1.0 } else { 1.0 };
    if word(i, b"inf") {
        finish(s, end, if word(i, b"infinity") { i + 8 } else { i + 3 });
        return from(sign * f64::INFINITY);
    }
    if word(i, b"nan") {
        finish(s, end, i + 3);
        return from(f64::NAN);
    }
    if at(s, i) == b'0' && at(s, i + 1) | 0x20 == b'x' {
        if let Some((v, used)) = hexadecimal(s, i + 2) {
            finish(s, end, used);
            if v.is_infinite() {
                set(ERANGE);
            }
            return from(sign * v);
        }
    }
    let start = i;
    let mut digits = 0;
    while at(s, i).is_ascii_digit() {
        (i, digits) = (i + 1, digits + 1);
    }
    if at(s, i) == b'.' {
        i += 1;
        while at(s, i).is_ascii_digit() {
            (i, digits) = (i + 1, digits + 1);
        }
    }
    if digits == 0 {
        finish(s, end, 0);
        return from(0.0);
    }
    if at(s, i) | 0x20 == b'e' {
        let k = i + 1 + usize::from(matches!(at(s, i + 1), b'+' | b'-'));
        if at(s, k).is_ascii_digit() {
            i = k;
            while at(s, i).is_ascii_digit() {
                i += 1;
            }
        }
    }
    finish(s, end, i);
    let text =
        core::str::from_utf8_unchecked(core::slice::from_raw_parts(s.add(first).cast(), i - first));
    let v = parse(text).unwrap_or_else(|| from(0.0));
    let nothing = (start..i)
        .take_while(|k| at(s, *k) | 0x20 != b'e')
        .all(|k| matches!(at(s, k), b'0' | b'.'));
    if infinite(&v) || (!nothing && parse("0").is_some_and(|zero| same(&v, &zero))) {
        set(ERANGE);
    }
    v
}

/// Whether both are zero, of either sign.
fn same<T>(a: &T, zero: &T) -> bool {
    // SAFETY: both are f32 or f64, whose zeros differ in the sign bit only.
    unsafe {
        let n = size_of::<T>();
        let byte =
            |p: *const T, i: usize| *p.cast::<u8>().add(i) & if i == n - 1 { 0x7f } else { 0xff };
        (0..n).all(|i| byte(a, i) == byte(zero, i))
    }
}

#[no_mangle]
pub unsafe extern "C" fn strtod(s: *const c_char, end: *mut *mut c_char) -> c_double {
    float(
        s,
        end,
        |t| t.parse::<f64>().ok(),
        |v| v,
        |v| v.is_infinite(),
    )
}

#[no_mangle]
pub unsafe extern "C" fn strtof(s: *const c_char, end: *mut *mut c_char) -> c_float {
    float(
        s,
        end,
        |t| t.parse::<f32>().ok(),
        |v| v as f32,
        |v| v.is_infinite(),
    )
}

#[no_mangle]
pub unsafe extern "C" fn strtod_l(
    s: *const c_char,
    end: *mut *mut c_char,
    _l: libc::locale_t,
) -> c_double {
    strtod(s, end)
}
