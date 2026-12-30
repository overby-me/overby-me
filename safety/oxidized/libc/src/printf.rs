//! `printf()` and its relatives. Positions (`%1$d`), wide characters and `long double` are missing, since nothing in Rust calls these, and so is `%n`,
//! since a text that writes to memory is of more use to an attacker.
use crate::util::sys;
use core::ffi::{c_char, c_int, c_uint, c_void, VaList};
use core::fmt::Write as _;
use core::ptr::null_mut;

/// Where the text goes: into a buffer with room for `room` bytes, or, if it grows, into one of malloc(). `len` counts all of it.
pub struct Out {
    p: *mut u8,
    room: usize,
    pub len: usize,
    grows: bool,
    failed: bool,
}

impl Out {
    unsafe fn push(&mut self, s: &[u8]) {
        if self.grows && self.len + s.len() > self.room {
            let room = (self.len + s.len()).next_power_of_two().max(64);
            let p = crate::malloc::realloc(self.p.cast(), room).cast::<u8>();
            if p.is_null() {
                self.failed = true;
                return;
            }
            (self.p, self.room) = (p, room);
        }
        if self.len < self.room {
            let n = s.len().min(self.room - self.len);
            self.p.add(self.len).copy_from_nonoverlapping(s.as_ptr(), n);
        }
        self.len += s.len();
    }

    unsafe fn fill(&mut self, c: u8, n: usize) {
        if !self.grows && self.len >= self.room {
            self.len += n;
            return;
        }
        for _ in 0..n {
            self.push(&[c]);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Spec {
    left: bool,
    zero: bool,
    plus: bool,
    space: bool,
    alternate: bool,
    width: usize,
    precision: Option<usize>,
}

/// With `prefix` in front, such as a sign, and zeros or spaces up to the width.
unsafe fn pad(out: &mut Out, s: Spec, prefix: &[u8], body: &[u8], zeros: usize, may_zero: bool) {
    let len = prefix.len() + zeros + body.len();
    let missing = s.width.saturating_sub(len);
    let zero = s.zero && !s.left && may_zero;
    if !s.left && !zero {
        out.fill(b' ', missing);
    }
    out.push(prefix);
    out.fill(b'0', zeros + if zero { missing } else { 0 });
    out.push(body);
    if s.left {
        out.fill(b' ', missing);
    }
}

unsafe fn integer(out: &mut Out, s: Spec, mut n: u64, sign: &[u8], base: u64, upper: bool) {
    let mut digits = [0_u8; 24];
    let mut i = digits.len();
    let zero = n == 0;
    while n > 0 {
        i -= 1;
        let d = (n % base) as u8;
        digits[i] = match d {
            0..=9 => b'0' + d,
            _ if upper => b'A' + d - 10,
            _ => b'a' + d - 10,
        };
        n /= base;
    }
    let len = digits.len() - i;
    let mut wanted = s.precision.unwrap_or(1);
    if s.alternate && base == 8 && wanted <= len {
        wanted = len + 1;
    }
    let prefix: &[u8] = match base {
        16 if s.alternate && !zero => {
            if upper {
                b"0X"
            } else {
                b"0x"
            }
        }
        _ => sign,
    };
    pad(
        out,
        s,
        prefix,
        &digits[i..],
        wanted.saturating_sub(len),
        s.precision.is_none(),
    );
}

/// `%a`. A number that is too small for a 1 in front has a 0 there, as with glibc.
unsafe fn hexadecimal(out: &mut Out, s: Spec, sign: &[u8], v: f64, upper: bool) {
    const DIGITS: usize = 13;
    let bits = v.to_bits();
    let (exponent, fraction) = ((bits >> 52 & 0x7ff) as i32, bits & ((1 << 52) - 1));
    let (mut m, exponent) = match exponent {
        0 if fraction == 0 => (0, 0),
        0 => (fraction, -1022),
        e => (1 << 52 | fraction, e - 1023),
    };
    let mut digits = s.precision.unwrap_or(DIGITS);
    let zeros = digits.saturating_sub(DIGITS);
    digits = digits.min(DIGITS);
    let cut = (DIGITS - digits) * 4;
    if cut > 0 {
        let (rest, half) = (m & ((1 << cut) - 1), 1 << (cut - 1));
        m >>= cut;
        m += u64::from(rest > half || (rest == half && m & 1 == 1));
    }
    if s.precision.is_none() {
        while digits > 0 && m & 15 == 0 {
            m >>= 4;
            digits -= 1;
        }
    }
    let mut line = crate::util::Line::new();
    let _ = write!(line, "{:x}", m >> (digits * 4));
    if digits > 0 || s.alternate {
        let _ = line.write_str(".");
    }
    if digits > 0 {
        let _ = write!(line, "{:0digits$x}", m & ((1 << (digits * 4)) - 1));
    }
    let front = line.as_bytes().len();
    let _ = write!(line, "p{exponent:+}");
    let mut body = [0; 40];
    let body = &mut body[..line.as_bytes().len()];
    body.copy_from_slice(line.as_bytes());
    let mut prefix = [0; 3];
    prefix[..sign.len()].copy_from_slice(sign);
    prefix[sign.len()..][..2].copy_from_slice(b"0x");
    let prefix = &mut prefix[..sign.len() + 2];
    if upper {
        body.make_ascii_uppercase();
        prefix.make_ascii_uppercase();
    }
    // Zeros for the precision belong in front of the exponent.
    let missing = s.width.saturating_sub(prefix.len() + body.len() + zeros);
    let zero = s.zero && !s.left;
    if !s.left && !zero {
        out.fill(b' ', missing);
    }
    out.push(prefix);
    out.fill(b'0', if zero { missing } else { 0 });
    out.push(&body[..front]);
    out.fill(b'0', zeros);
    out.push(&body[front..]);
    if s.left {
        out.fill(b' ', missing);
    }
}

unsafe fn float(out: &mut Out, s: Spec, v: f64, kind: u8) {
    let upper = kind.is_ascii_uppercase();
    let kind = kind.to_ascii_lowercase();
    let sign: &[u8] = if v.is_sign_negative() {
        b"-"
    } else if s.plus {
        b"+"
    } else if s.space {
        b" "
    } else {
        b""
    };
    let v = v.abs();
    if !v.is_finite() {
        let text: &[u8] = match (v.is_nan(), upper) {
            (true, false) => b"nan",
            (true, true) => b"NAN",
            (false, false) => b"inf",
            (false, true) => b"INF",
        };
        return pad(out, s, sign, text, 0, false);
    }
    if kind == b'a' {
        return hexadecimal(out, s, sign, v, upper);
    }
    let precision = s.precision.unwrap_or(6);
    let mut text = Out {
        p: null_mut(),
        room: 0,
        len: 0,
        grows: true,
        failed: false,
    };
    struct W<'a>(&'a mut Out);
    impl core::fmt::Write for W<'_> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            // SAFETY: it grows.
            unsafe { self.0.push(s.as_bytes()) };
            Ok(())
        }
    }
    /// Rust writes `1.5e3`, C at least two digits and a sign.
    fn scientific(w: &mut W<'_>, v: f64, precision: usize, trim: bool, dot: bool) -> i32 {
        let mut line = crate::util::Line::new();
        let _ = write!(line, "{v:.*e}", precision.min(400));
        let all = line.as_bytes();
        let e = all.iter().position(|c| *c == b'e').unwrap_or(all.len());
        let mut digits = &all[..e];
        if trim && digits.contains(&b'.') {
            while let [rest @ .., b'0'] = digits {
                digits = rest;
            }
            digits = digits.strip_suffix(b".").unwrap_or(digits);
        }
        let negative = all.get(e + 1) == Some(&b'-');
        let exponent = crate::util::number(&all[(e + 1 + usize::from(negative)).min(all.len())..])
            .unwrap_or(0) as i32;
        let exponent = if negative { -exponent } else { exponent };
        let _ = w.write_str(core::str::from_utf8(digits).unwrap_or(""));
        if dot && !digits.contains(&b'.') {
            let _ = w.write_str(".");
        }
        let _ = write!(
            w,
            "e{}{:02}",
            if exponent < 0 { '-' } else { '+' },
            exponent.abs()
        );
        exponent
    }
    match kind {
        b'f' => {
            let _ = write!(W(&mut text), "{v:.precision$}");
            if precision == 0 && s.alternate {
                text.push(b".");
            }
        }
        b'e' => drop(scientific(
            &mut W(&mut text),
            v,
            precision,
            false,
            s.alternate,
        )),
        _ => {
            let p = precision.max(1);
            let x = scientific(&mut W(&mut text), v, p - 1, !s.alternate, s.alternate);
            if (-4..p as i32).contains(&x) {
                text.len = 0;
                let decimals = (p as i32 - 1 - x) as usize;
                let _ = write!(W(&mut text), "{v:.decimals$}");
                if decimals == 0 && s.alternate {
                    text.push(b".");
                }
                if !s.alternate && core::slice::from_raw_parts(text.p, text.len).contains(&b'.') {
                    while *text.p.add(text.len - 1) == b'0' {
                        text.len -= 1;
                    }
                    text.len -= usize::from(*text.p.add(text.len - 1) == b'.');
                }
            }
        }
    }
    if text.p.is_null() {
        out.failed = true;
        return;
    }
    let body = core::slice::from_raw_parts_mut(text.p, text.len);
    if upper {
        body.make_ascii_uppercase();
    }
    pad(out, s, sign, body, 0, true);
    crate::malloc::free(text.p.cast());
}

unsafe fn format(out: &mut Out, mut f: *const c_char, args: &mut VaList<'_>) {
    let before = crate::errno::get();
    while *f != 0 {
        if *f as u8 != b'%' {
            let n = crate::mem::strchrnul(f, c_int::from(b'%')) as usize - f as usize;
            out.push(core::slice::from_raw_parts(f.cast(), n));
            f = f.add(n);
            continue;
        }
        f = f.add(1);
        let mut s = Spec::default();
        loop {
            match *f as u8 {
                b'-' => s.left = true,
                b'0' => s.zero = true,
                b'+' => s.plus = true,
                b' ' => s.space = true,
                b'#' => s.alternate = true,
                _ => break,
            }
            f = f.add(1);
        }
        let number = |f: &mut *const c_char, args: &mut VaList<'_>| -> i64 {
            if **f as u8 == b'*' {
                *f = f.add(1);
                return i64::from(args.next_arg::<c_int>());
            }
            let mut n = 0_i64;
            while (**f as u8).is_ascii_digit() {
                n = (n * 10 + i64::from(**f as u8 - b'0')).min(i64::from(c_int::MAX));
                *f = f.add(1);
            }
            n
        };
        let width = number(&mut f, args);
        s.left |= width < 0;
        s.width = width.unsigned_abs() as usize;
        if *f as u8 == b'.' {
            f = f.add(1);
            s.precision = usize::try_from(number(&mut f, args)).ok();
        }
        // How many bytes an integer has.
        let mut size = 4;
        loop {
            match *f as u8 {
                b'h' => size /= 2,
                b'l' | b'j' | b'z' | b't' | b'q' => size = 8,
                _ => break,
            }
            f = f.add(1);
        }
        let unsigned = |args: &mut VaList<'_>| match size {
            8 => args.next_arg::<u64>(),
            4 => u64::from(args.next_arg::<c_uint>()),
            2 => u64::from(args.next_arg::<c_uint>() as u16),
            _ => u64::from(args.next_arg::<c_uint>() as u8),
        };
        let conversion = *f as u8;
        match conversion {
            b'd' | b'i' => {
                let v = match size {
                    8 => args.next_arg::<i64>(),
                    4 => i64::from(args.next_arg::<c_int>()),
                    2 => i64::from(args.next_arg::<c_int>() as i16),
                    _ => i64::from(args.next_arg::<c_int>() as i8),
                };
                let sign: &[u8] = if v < 0 {
                    b"-"
                } else if s.plus {
                    b"+"
                } else if s.space {
                    b" "
                } else {
                    b""
                };
                integer(out, s, v.unsigned_abs(), sign, 10, false);
            }
            b'u' => integer(out, s, unsigned(args), b"", 10, false),
            b'o' => integer(out, s, unsigned(args), b"", 8, false),
            b'x' | b'X' => integer(out, s, unsigned(args), b"", 16, conversion == b'X'),
            b'p' => {
                let v = args.next_arg::<usize>();
                if v == 0 {
                    pad(out, s, b"", b"(nil)", 0, false);
                } else {
                    integer(
                        out,
                        Spec {
                            alternate: true,
                            ..s
                        },
                        v as u64,
                        b"",
                        16,
                        false,
                    );
                }
            }
            b'c' => pad(out, s, b"", &[args.next_arg::<c_int>() as u8], 0, false),
            b's' => {
                let p = args.next_arg::<*const c_char>();
                let p = if p.is_null() { c"(null)".as_ptr() } else { p };
                let n = s
                    .precision
                    .map_or_else(|| crate::mem::strlen(p), |n| crate::mem::strnlen(p, n));
                pad(
                    out,
                    s,
                    b"",
                    core::slice::from_raw_parts(p.cast(), n),
                    0,
                    false,
                );
            }
            b'm' => {
                let mut line = crate::util::Line::new();
                crate::stdio::describe(before, &mut line);
                pad(out, s, b"", line.as_bytes(), 0, false);
            }
            b'a' | b'A' | b'e' | b'E' | b'f' | b'F' | b'g' | b'G' => {
                float(out, s, args.next_arg::<f64>(), conversion)
            }
            b'%' => out.push(b"%"),
            // Whatever comes after this one would be read from the wrong place.
            _ => crate::process::die(),
        }
        f = f.add(1);
    }
}

fn count(len: usize) -> c_int {
    c_int::try_from(len).unwrap_or_else(|_| {
        crate::errno::set(libc::EOVERFLOW);
        -1
    })
}

#[no_mangle]
pub unsafe extern "C" fn vsnprintf(
    s: *mut c_char,
    n: usize,
    f: *const c_char,
    mut args: VaList<'_>,
) -> c_int {
    let mut out = Out {
        p: s.cast(),
        room: n.saturating_sub(1),
        len: 0,
        grows: false,
        failed: false,
    };
    format(&mut out, f, &mut args);
    if n > 0 {
        *s.add(out.len.min(n - 1)) = 0;
    }
    count(out.len)
}

#[no_mangle]
pub unsafe extern "C" fn vasprintf(
    s: *mut *mut c_char,
    f: *const c_char,
    mut args: VaList<'_>,
) -> c_int {
    let mut out = Out {
        p: null_mut(),
        room: 0,
        len: 0,
        grows: true,
        failed: false,
    };
    format(&mut out, f, &mut args);
    out.push(&[0]);
    if out.failed {
        crate::malloc::free(out.p.cast());
        return crate::errno::fail(libc::ENOMEM);
    }
    *s = out.p.cast();
    (out.len - 1) as c_int
}

unsafe fn to_fd(fd: c_int, f: *const c_char, args: VaList<'_>) -> c_int {
    let mut p = null_mut();
    let n = vasprintf(&raw mut p, f, args);
    if n >= 0 {
        sys!(libc::SYS_write, fd, p, n as usize);
        crate::malloc::free(p.cast());
    }
    n
}

#[no_mangle]
pub unsafe extern "C" fn snprintf(s: *mut c_char, n: usize, f: *const c_char, args: ...) -> c_int {
    vsnprintf(s, n, f, args)
}

#[no_mangle]
pub unsafe extern "C" fn sprintf(s: *mut c_char, f: *const c_char, args: ...) -> c_int {
    vsnprintf(s, c_int::MAX as usize, f, args)
}

#[no_mangle]
pub unsafe extern "C" fn asprintf(s: *mut *mut c_char, f: *const c_char, args: ...) -> c_int {
    vasprintf(s, f, args)
}

#[no_mangle]
pub unsafe extern "C" fn dprintf(fd: c_int, f: *const c_char, args: ...) -> c_int {
    to_fd(fd, f, args)
}

/// What C code calls that was compiled with `_FORTIFY_SOURCE`.
#[no_mangle]
pub unsafe extern "C" fn __asprintf_chk(
    s: *mut *mut c_char,
    _flag: c_int,
    f: *const c_char,
    args: ...
) -> c_int {
    vasprintf(s, f, args)
}

#[no_mangle]
pub unsafe extern "C" fn __snprintf_chk(
    s: *mut c_char,
    n: usize,
    _flag: c_int,
    room: usize,
    f: *const c_char,
    args: ...
) -> c_int {
    if n > room {
        __chk_fail();
    }
    vsnprintf(s, n, f, args)
}

#[no_mangle]
pub unsafe extern "C" fn __vsnprintf_chk(
    s: *mut c_char,
    n: usize,
    _flag: c_int,
    room: usize,
    f: *const c_char,
    args: VaList<'_>,
) -> c_int {
    if n > room {
        __chk_fail();
    }
    vsnprintf(s, n, f, args)
}

#[no_mangle]
pub unsafe extern "C" fn __fprintf_chk(
    file: *mut c_void,
    _flag: c_int,
    f: *const c_char,
    args: ...
) -> c_int {
    crate::stdio::print(file, f, args)
}

#[no_mangle]
pub unsafe extern "C" fn __printf_chk(_flag: c_int, f: *const c_char, args: ...) -> c_int {
    to_fd(1, f, args)
}

#[no_mangle]
pub unsafe extern "C" fn printf(f: *const c_char, args: ...) -> c_int {
    to_fd(1, f, args)
}

#[no_mangle]
pub unsafe extern "C" fn fprintf(file: *mut c_void, f: *const c_char, args: ...) -> c_int {
    crate::stdio::print(file, f, args)
}

#[no_mangle]
pub extern "C" fn __chk_fail() -> ! {
    let mut line = crate::util::Line::new();
    line.push(b"libc: a buffer is too small for what was to be written\n");
    line.write_to(2);
    crate::process::die()
}

macro_rules! checked {
    ($($name:ident $real:ident $from:ty;)*) => {$(
        #[no_mangle]
        pub unsafe extern "C" fn $name(d: *mut c_void, s: $from, n: usize, room: usize) -> *mut c_void {
            if n > room {
                __chk_fail();
            }
            crate::mem::$real(d, s, n)
        }
    )*};
}

checked! {
    __memcpy_chk memcpy *const c_void;
    __memmove_chk memmove *const c_void;
    __memset_chk memset c_int;
}
