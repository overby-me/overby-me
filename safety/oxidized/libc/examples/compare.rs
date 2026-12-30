//! Calls the functions of the C library that it was linked with and prints what they do. Linked with glibc and with ours the output has to be
//! the same: tests/compare.nu does that. Only what both promise is printed, no addresses, times or process IDs.
#![allow(
    clippy::float_cmp,
    clippy::missing_assert_message,
    clippy::multiple_unsafe_ops_per_block,
    clippy::panic,
    clippy::too_many_lines,
    clippy::undocumented_unsafe_blocks,
    clippy::unwrap_used,
    reason = "it does nothing but call functions of C, and stops at the first surprise"
)]

use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString};
use std::ptr::{null, null_mut};

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 11) as usize % n
    }

    fn pick<'a, T: ?Sized>(&mut self, l: &[&'a T]) -> &'a T {
        l[self.below(l.len())]
    }
}

fn c(s: &str) -> CString {
    CString::new(s).unwrap_or_default()
}

fn errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn clear() {
    unsafe { *libc::__errno_location() = 0 };
}

unsafe fn text(p: *const c_char) -> String {
    if p.is_null() {
        "NULL".to_owned()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

/// A sum over results of which nobody wants to read a million.
struct Sum(u64, u64);

impl Sum {
    fn add(&mut self, v: &[u8]) {
        if std::env::var_os("VERBOSE").is_some() {
            println!("{}", v.escape_ascii());
        }
        for b in v {
            self.0 = (self.0 ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3);
        }
        self.1 += 1;
    }

    fn print(&self, what: &str) {
        println!("{what}: {} results, {:016x}", self.1, self.0);
    }
}

fn sum() -> Sum {
    Sum(0xcbf2_9ce4_8422_2325, 0)
}

fn sign(n: c_int) -> i8 {
    n.signum() as i8
}

/// Memory functions at all sizes and offsets that take another path, checked against loops.
fn memory() {
    let mut r = Random(1);
    let mut s = sum();
    let sizes: Vec<usize> = (0..300)
        .chain([
            511, 512, 1000, 1023, 1024, 2047, 2048, 2049, 4096, 5000, 70_000,
        ])
        .collect();
    for &n in &sizes {
        for offset in [0, 1, 7, 15, 16, 33] {
            let from: Vec<u8> = (0..n + 64).map(|_| r.next() as u8).collect();
            let mut to = vec![0xaa_u8; n + 128];
            unsafe {
                libc::memcpy(
                    to.as_mut_ptr().add(offset).cast(),
                    from.as_ptr().add(3).cast(),
                    n,
                )
            };
            assert!(
                to[offset..offset + n] == from[3..3 + n]
                    && to[..offset]
                        .iter()
                        .chain(&to[offset + n..])
                        .all(|b| *b == 0xaa),
                "memcpy {n} {offset}"
            );
            unsafe { libc::memset(to.as_mut_ptr().add(offset).cast(), 0x155, n) };
            assert!(
                to[offset..offset + n].iter().all(|b| *b == 0x55)
                    && to[..offset]
                        .iter()
                        .chain(&to[offset + n..])
                        .all(|b| *b == 0xaa),
                "memset {n}"
            );
            for shift in [1_isize, -1, 16, -16, 63, -63, 200, -200] {
                let mut a: Vec<u8> = (0..n + 512).map(|_| r.next() as u8).collect();
                let mut b = a.clone();
                let at = (256 + shift) as usize;
                b.copy_within(256..256 + n, at);
                unsafe {
                    libc::memmove(a.as_mut_ptr().add(at).cast(), a.as_ptr().add(256).cast(), n)
                };
                assert!(a == b, "memmove {n} {shift}");
            }
            let mut other = from.clone();
            if n > 0 {
                let k = 3 + r.below(n);
                other[k] = other[k].wrapping_add(r.below(3) as u8);
            }
            let v = unsafe {
                libc::memcmp(from.as_ptr().add(3).cast(), other.as_ptr().add(3).cast(), n)
            };
            s.add(&[sign(v) as u8]);
            let what = from[from.len() / 2];
            let p = unsafe { libc::memchr(from.as_ptr().add(offset).cast(), c_int::from(what), n) };
            let k = from[offset.min(from.len())..]
                .iter()
                .take(n)
                .position(|b| *b == what);
            assert!(
                k == (!p.is_null()).then(|| p as usize - from.as_ptr() as usize - offset),
                "memchr {n}"
            );
        }
    }
    for n in sizes {
        for offset in 0..17 {
            let mut t = vec![b'x'; offset + n + 1];
            t[offset + n] = 0;
            let p = unsafe { t.as_ptr().add(offset).cast::<c_char>() };
            assert_eq!(unsafe { libc::strlen(p) }, n);
            s.add(&(unsafe { libc::strnlen(p, 100) } as u64).to_le_bytes());
        }
    }
    let words = [
        "", "a", "ab", "b", "abc", "ABC", "abx", "a.b", "äö", "zz", "aab", "aaab",
    ];
    for a in words {
        for b in words {
            let (x, y) = (c(a), c(b));
            unsafe {
                s.add(&[
                    sign(libc::strcmp(x.as_ptr(), y.as_ptr())) as u8,
                    sign(libc::strncmp(x.as_ptr(), y.as_ptr(), 2)) as u8,
                ]);
                s.add(&[sign(libc::strcasecmp(x.as_ptr(), y.as_ptr())) as u8]);
                s.add(&(libc::strspn(x.as_ptr(), y.as_ptr()) as u64).to_le_bytes());
                s.add(&(libc::strcspn(x.as_ptr(), y.as_ptr()) as u64).to_le_bytes());
                s.add(text(libc::strstr(x.as_ptr(), y.as_ptr())).as_bytes());
                s.add(
                    text(libc::strchr(
                        x.as_ptr(),
                        c_int::from(b.bytes().next().unwrap_or(0)),
                    ))
                    .as_bytes(),
                );
                s.add(
                    text(libc::strrchr(
                        x.as_ptr(),
                        c_int::from(b.bytes().next().unwrap_or(0)),
                    ))
                    .as_bytes(),
                );
            }
        }
    }
    s.print("memory and strings");
}

fn numbers() {
    let mut r = Random(2);
    let mut s = sum();
    let pieces = [
        "0",
        "1",
        "9",
        "12",
        "0x",
        "x",
        "f",
        "7f",
        " ",
        "-",
        "+",
        ".",
        "e",
        "E",
        "5",
        "p",
        "00",
        "z",
        "_",
        "inf",
        "nan",
        "infinity",
        "\t",
        "99999999999",
        "308",
    ];
    let mut texts: Vec<String> = [
        "9223372036854775807",
        "9223372036854775808",
        "-9223372036854775808",
        "-9223372036854775809",
        "18446744073709551615",
        "18446744073709551616",
        "1e400",
        "-1e400",
        "1e-400",
        "4.9e-324",
        "2.4e-324",
        "0x1.8p3",
        "0x.8",
        "0x",
        "0xg",
        "1e",
        "1e+",
        "1.7976931348623157e308",
        "0.1",
        ".5",
        "5.",
        ".",
        "1_000",
        "0b11",
        "  12abc",
        "0777",
        "08",
        "+-3",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    for _ in 0..20_000 {
        texts.push((0..1 + r.below(6)).map(|_| r.pick(&pieces)).collect());
    }
    for t in &texts {
        let t = c(t);
        for base in [0, 2, 8, 10, 16, 36, 1] {
            clear();
            let mut end = null_mut();
            let v = unsafe { libc::strtol(t.as_ptr(), &raw mut end, base) };
            let used = if base == 1 {
                0
            } else {
                end as usize - t.as_ptr() as usize
            };
            s.add(format!("{v} {used} {} ", errno()).as_bytes());
            clear();
            let v = unsafe { libc::strtoul(t.as_ptr(), &raw mut end, base) };
            let used = if base == 1 {
                0
            } else {
                end as usize - t.as_ptr() as usize
            };
            s.add(format!("{v} {used} {}", errno()).as_bytes());
        }
        clear();
        let mut end = null_mut();
        let v = unsafe { libc::strtod(t.as_ptr(), &raw mut end) };
        // Results that are too small for all digits set errno in glibc and not in ours.
        let e = if v != 0.0 && v.abs() < f64::MIN_POSITIVE {
            0
        } else {
            errno()
        };
        let line = format!("{v:?} {} {e}", end as usize - t.as_ptr() as usize);
        if texts.len() < 100 {
            println!("strtod {t:?}: {line}");
        }
        s.add(line.as_bytes());
    }
    s.print("strtol, strtoul, strtod");
}

macro_rules! math {
    ($one:ident $two:ident; $($name:ident)*; $($pair:ident)*) => {
        #[link(name = "m")]
        extern "C" {
            $(fn $name(x: $one) -> $one;)*
            $(fn $pair(x: $one, y: $one) -> $one;)*
        }
        const $two: (&[(&str, unsafe extern "C" fn($one) -> $one)], &[(&str, unsafe extern "C" fn($one, $one) -> $one)]) =
            (&[$((stringify!($name), $name)),*], &[$((stringify!($pair), $pair)),*]);
    };
}

/// Rust has some of these itself, as weak symbols, and the linker takes them for glibc's. Ours cannot load anything, but is linked in front of them.
fn in_libm<T: Copy>(name: &str, linked: &T) -> T {
    assert_eq!(size_of::<T>(), size_of::<usize>());
    unsafe {
        let library = libc::dlopen(c"libm.so.6".as_ptr(), libc::RTLD_NOW);
        if library.is_null() {
            return *linked;
        }
        let f = libc::dlsym(library, c(name).as_ptr());
        assert!(!f.is_null(), "{name}");
        std::mem::transmute_copy(&f)
    }
}

/// The two libraries round the last bit differently where a result has no exact value, so of these only the first digits are compared.
fn mathematics() {
    math!(f64 EXACT; ceil fabs floor rint round roundeven sqrt trunc; copysign fdim fmax fmin fmod remainder);
    math!(f32 EXACT_F; ceilf fabsf floorf rintf roundf roundevenf sqrtf truncf; copysignf fdimf fmaxf fminf fmodf remainderf);
    math!(f64 NEAR; acos acosh asin asinh atan atanh cbrt cos cosh erf erfc exp exp2 exp10 expm1 log log10 log1p log2 sin sinh tan tanh tgamma; atan2 hypot pow);
    math!(f32 NEAR_F; acosf acoshf asinf asinhf atanf atanhf cbrtf cosf coshf erff erfcf expf exp2f exp10f expm1f logf log10f log1pf log2f sinf sinhf tanf tanhf tgammaf; atan2f hypotf powf);
    extern "C" {
        fn fma(x: f64, y: f64, z: f64) -> f64;
        fn ldexp(x: f64, n: c_int) -> f64;
        fn lgamma_r(x: f64, sign: *mut c_int) -> f64;
    }
    // The sign of what is not a number is anybody's.
    let bits = |v: f64| if v.is_nan() { 0 } else { v.to_bits() };
    let bits_f = |v: f32| if v.is_nan() { 0 } else { v.to_bits() };
    let mut r = Random(77);
    let special = [
        0.0,
        -0.0,
        1.0,
        -1.0,
        0.5,
        2.5,
        -2.5,
        1e300,
        5e-324,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];
    let mut inputs: Vec<(f64, f64)> = special
        .iter()
        .flat_map(|x| special.map(|y| (*x, y)))
        .collect();
    for _ in 0..20_000 {
        inputs.push((f64::from_bits(r.next()), f64::from_bits(r.next())));
        let small = |n: u64| (n >> 11) as f64 / (1_u64 << 53) as f64 * 200.0 - 100.0;
        inputs.push((small(r.next()), small(r.next())));
    }
    for (name, f) in EXACT.0 {
        let f = in_libm(name, f);
        let mut s = sum();
        for (x, _) in &inputs {
            s.add(&bits(unsafe { f(*x) }).to_le_bytes());
        }
        s.print(name);
    }
    for (name, f) in EXACT.1 {
        let f = in_libm(name, f);
        let mut s = sum();
        for (x, y) in &inputs {
            s.add(&bits(unsafe { f(*x, *y) }).to_le_bytes());
        }
        s.print(name);
    }
    for (name, f) in EXACT_F.0 {
        let f = in_libm(name, f);
        let mut s = sum();
        for (x, _) in &inputs {
            s.add(&bits_f(unsafe { f(*x as f32) }).to_le_bytes());
        }
        s.print(name);
    }
    for (name, f) in EXACT_F.1 {
        let f = in_libm(name, f);
        let mut s = sum();
        for (x, y) in &inputs {
            s.add(&bits_f(unsafe { f(*x as f32, *y as f32) }).to_le_bytes());
        }
        s.print(name);
    }
    let mut s = sum();
    let fma = in_libm("fma", &(fma as unsafe extern "C" fn(f64, f64, f64) -> f64));
    for (x, y) in &inputs {
        s.add(&bits(unsafe { fma(*x, *y, 0.1) }).to_le_bytes());
        s.add(&bits(unsafe { ldexp(*x, *y as c_int) }).to_le_bytes());
    }
    s.print("fma, ldexp");
    for (i, (name, f)) in NEAR.0.iter().enumerate() {
        let few: Vec<_> = special
            .iter()
            .copied()
            .chain((0..12).map(|_| (r.next() >> 11) as f64 / (1_u64 << 52) as f64 - 0.9))
            .map(|x| {
                format!(
                    "{:.10e} {:.4e}",
                    unsafe { f(x) }.abs(),
                    unsafe { NEAR_F.0[i].1(x as f32) }.abs()
                )
            })
            .collect();
        println!("{name}: {few:?}");
    }
    for (i, (name, f)) in NEAR.1.iter().enumerate() {
        let few: Vec<_> = inputs
            .iter()
            .take(200)
            .map(|(x, y)| {
                format!(
                    "{:.10e} {:.4e}",
                    unsafe { f(*x, *y) }.abs(),
                    unsafe { NEAR_F.1[i].1(*x as f32, *y as f32) }.abs()
                )
            })
            .collect();
        println!("{name}: {few:?}");
    }
    for x in [0.5, 1.5, -0.5, -1.5, 30.0] {
        let mut sign = 7;
        let v = unsafe { lgamma_r(x, &raw mut sign) };
        println!("lgamma_r {x}: {v:.10e} {sign}");
    }
}

macro_rules! show {
    ($f:literal $(, $a:expr)*) => {{
        let mut b = [0 as c_char; 300];
        let n = unsafe { libc::snprintf(b.as_mut_ptr(), 300, $f.as_ptr() $(, $a)*) };
        println!("{:?} -> {n} {:?}", $f, unsafe { CStr::from_ptr(b.as_ptr()) });
    }};
}

fn printing() {
    let word = c"word".as_ptr();
    show!(c"%d %i %u", -5, 7, 4_000_000_000_u32);
    show!(c"%5d|%-5d|%05d|%+d|% d", 42, 42, 42, 42, 42);
    show!(c"%.3d|%8.3d|%-8.3d|%.0d|%.0d", 5, 5, 5, 0, 1);
    show!(c"%x %X %#x %#X %#o %o %#x", 255, 255, 255, 255, 8, 8, 0);
    show!(c"%ld %lu %lx %lld", i64::MIN, u64::MAX, u64::MAX, -1_i64);
    show!(c"%hhd %hhu %hd %hu", 300, 300, 70_000, 70_000);
    show!(c"%zu %zd %jd", usize::MAX, -1_isize, 5_i64);
    show!(c"%s|%10s|%-10s|%.2s|%.10s", word, word, word, word, word);
    show!(c"%*d|%-*d|%.*s", 6, 42, 6, 42, 3, word);
    show!(c"%c%c%5c%%", 97, 98, 99);
    show!(c"%p", 0x1234_usize as *const c_void);
    show!(c"%p", null::<c_void>());
    for v in [
        0.0,
        1.0,
        -1.5,
        0.1,
        123_456.789,
        1e-5,
        1e10,
        1e100,
        2.5,
        3.5,
        0.000_012_345,
        999_999.5,
        1e15,
        f64::MAX,
        5e-324,
        f64::INFINITY,
        f64::NEG_INFINITY,
        -0.0,
    ] {
        show!(
            c"%f|%.0f|%.2f|%10.3f|%-10.1f|%010.2f|%+.1f",
            v,
            v,
            v,
            v,
            v,
            v,
            v
        );
        show!(c"%e|%.0e|%.3E|%g|%.3g|%G|%.10g", v, v, v, v, v, v, v);
    }
    let mut r = Random(5);
    let mut s = sum();
    for i in 0..60_000_u64 {
        let v = match i % 4 {
            0 => f64::from_bits(r.next()),
            1 => f64::from_bits(r.next() >> 12),
            2 => (r.below(4000) as f64 - 2000.0) / 16.0,
            _ => f64::from_bits(r.next() >> 48 << 48),
        };
        let mut format = "%".to_owned();
        for flag in ['#', '0', '-', '+', ' '] {
            if r.below(4) == 0 {
                format.push(flag);
            }
        }
        if r.below(3) == 0 {
            format += &r.below(30).to_string();
        }
        if r.below(3) != 0 {
            format += &format!(".{}", r.below(20));
        }
        format.push(['a', 'A', 'e', 'E', 'f', 'F', 'g', 'G'][r.below(8)]);
        let mut b = [0 as c_char; 400];
        let n = unsafe { libc::snprintf(b.as_mut_ptr(), 400, c(&format).as_ptr(), v) };
        s.add(format!("{format} {n} {}", unsafe { text(b.as_ptr()) }).as_bytes());
    }
    s.print("doubles");
    for (format, n) in [
        (c"%.*u", i32::MAX),
        (c"%.*u ", i32::MAX),
        (c"%*u", i32::MIN + 1),
    ] {
        clear();
        let n = unsafe { libc::snprintf(null_mut(), 0, format.as_ptr(), n, 0) };
        println!("longest: {n} {}", errno());
    }
    let mut small = [0x7f as c_char; 5];
    let n = unsafe { libc::snprintf(small.as_mut_ptr(), 5, c"%s".as_ptr(), c"longer".as_ptr()) };
    println!("cut off: {n} {small:?}");
    println!("size 0: {}", unsafe {
        libc::snprintf(null_mut(), 0, c"%d".as_ptr(), 12345)
    });
    for e in -1..140 {
        let mut b = [0 as c_char; 100];
        let r = unsafe { libc::strerror_r(e, b.as_mut_ptr(), 100) };
        println!("error {e}: {r} {:?}", unsafe { CStr::from_ptr(b.as_ptr()) });
    }
}

fn show_tm(t: &libc::tm) -> String {
    format!(
        "{}-{}-{} {}:{}:{} w{} y{} dst{} {}",
        t.tm_year,
        t.tm_mon,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec,
        t.tm_wday,
        t.tm_yday,
        t.tm_isdst,
        t.tm_gmtoff
    )
}

unsafe extern "C" {
    fn tzset();
    #[link_name = "tzname"]
    static mut TZNAME: [*const c_char; 2];
    static mut timezone: c_long;
    static mut daylight: c_int;
    fn strftime(s: *mut c_char, max: usize, format: *const c_char, tm: *const libc::tm) -> usize;
}

fn time(zones: &[&str], many: i64) {
    let mut r = Random(3);
    for zone in zones {
        let mut s = sum();
        unsafe {
            libc::setenv(c"TZ".as_ptr(), c(zone).as_ptr(), 1);
            tzset();
            println!(
                "{zone:?}: {} {} {} {}",
                text((&raw const TZNAME).cast::<*const c_char>().read()),
                text((&raw const TZNAME).cast::<*const c_char>().add(1).read()),
                (&raw const timezone).read(),
                (&raw const daylight).read()
            );
        }
        for i in 0..many {
            // Close to now, far away, and at the hours that a change is likely in.
            let t = match i % 4 {
                0 => r.next() as i64 % 4_000_000_000,
                1 => r.next() as i64 % 60_000_000_000,
                2 => 1_700_000_000 + i * 1800,
                _ => -(r.next() as i64 % 5_000_000_000),
            };
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            let ok = !unsafe { libc::localtime_r(&raw const t, &raw mut tm) }.is_null();
            let line = format!("{t} {ok} {} {}", show_tm(&tm), unsafe { text(tm.tm_zone) });
            s.add(line.as_bytes());
            let mut buffer = [0_u8; 400];
            let f = c"%a %A %b %B %c %C %d %D %e %F %g %G %H %I %j %k %l %m %M %p %P %r %R %S %T %u %U %V %w %W %x %X %y %Y %z %Z %% %5d %-d %_m %^a %010Y";
            let n = unsafe { strftime(buffer.as_mut_ptr().cast(), 400, f.as_ptr(), &raw const tm) };
            s.add(&buffer[..n]);
            show_ctime(&mut s, t);
            for dst in [tm.tm_isdst, -1] {
                let mut back = tm;
                back.tm_isdst = dst;
                let b = unsafe { libc::mktime(&raw mut back) };
                // In the hour that happens twice both answers are right, if nobody says which one it is.
                if dst >= 0 || b == t {
                    s.add(format!("{b} {}", show_tm(&back)).as_bytes());
                } else if (b - t).abs() > 7200 {
                    s.add(format!("{t} came back as {b}").as_bytes());
                }
            }
            let mut other = tm;
            other.tm_mday += r.below(80) as c_int - 40;
            other.tm_mon += r.below(30) as c_int - 15;
            other.tm_sec -= r.below(100_000) as c_int;
            let mut g = other;
            let all = [0, 1, -1].map(|dst| {
                let mut m = other;
                m.tm_isdst = dst;
                (
                    unsafe { libc::mktime(&raw mut m) },
                    m,
                    dst < 0 || m.tm_isdst == dst,
                )
            });
            // Nothing to rely on: summer time in winter, and what an hour is that happens twice, if nobody says which one.
            let twice =
                (all[0].2 && all[1].2) || ["Africa/Casablanca", "Europe/Dublin"].contains(zone);
            for (t, m, fits) in &all[..if twice { 2 } else { 3 }] {
                if *fits {
                    s.add(format!("{}: {t} {}", show_tm(&other), show_tm(m)).as_bytes());
                }
            }
            s.add(format!("{} {}", unsafe { libc::timegm(&raw mut g) }, show_tm(&g)).as_bytes());
        }
        s.print(zone);
    }
}

/// Every zone that the system has, a second before, at, and after each change that it knows of, and at times for which only the rule at the end of
/// the file is there.
fn all_zones() {
    fn files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            // Those in `right` count leap seconds, which ours does not.
            if p.file_name() == Some("right".as_ref()) {
                continue;
            }
            if p.is_dir() {
                files(&p, out);
            } else {
                out.push(p);
            }
        }
    }
    /// The times in the second part of a file, which are those with 64 bits.
    fn changes(b: &[u8]) -> Option<Vec<i64>> {
        let count = |at: usize, i: usize| {
            Some(u32::from_be_bytes(b.get(at + 20 + i * 4..)?.get(..4)?.try_into().ok()?) as usize)
        };
        if b.get(..4)? != b"TZif" || *b.get(4)? < b'2' {
            return None;
        }
        let [utc, std, leap, times, types, chars] = [0, 1, 2, 3, 4, 5].map(|i| count(0, i));
        let second = 44 + times? * 5 + types? * 6 + chars? + leap? * 8 + std? + utc?;
        let n = count(second, 3)?;
        Some(
            b.get(second + 44..)?
                .chunks_exact(8)
                .take(n)
                .map(|t| i64::from_be_bytes(t.try_into().unwrap()))
                .collect(),
        )
    }
    let dir = std::env::var("TZDIR").unwrap_or_else(|_| "/usr/share/zoneinfo".to_owned());
    let mut all = Vec::new();
    files(dir.as_ref(), &mut all);
    all.sort();
    let mut r = Random(8);
    let mut regions = std::collections::BTreeMap::<String, (Sum, usize, usize)>::new();
    for p in all {
        let Some(changes) = std::fs::read(&p).ok().and_then(|b| changes(&b)) else {
            continue;
        };
        let name = p.strip_prefix(&dir).unwrap().to_str().unwrap();
        unsafe {
            libc::setenv(c"TZ".as_ptr(), c(name).as_ptr(), 1);
            tzset();
        }
        let region = name.split_once('/').map_or("", |(region, _)| region);
        let (s, zones, times) = regions
            .entry(region.to_owned())
            .or_insert_with(|| (sum(), 0, 0));
        *zones += 1;
        let later = (0..200).map(|_| 2_100_000_000 + r.next() as i64 % 4_000_000_000);
        // Before 1900 is the time of the sun, with a change that some tables put at the beginning of all time.
        for t in changes
            .iter()
            .filter(|t| **t > -5_000_000_000)
            .flat_map(|t| [t - 1, *t, t + 1])
            .chain(later)
        {
            *times += 1;
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            unsafe { libc::localtime_r(&raw const t, &raw mut tm) };
            s.add(
                format!("{name} {t} {} {}", show_tm(&tm), unsafe {
                    text(tm.tm_zone)
                })
                .as_bytes(),
            );
            s.add(&unsafe { libc::mktime(&raw mut tm) }.to_le_bytes());
        }
    }
    for (region, (s, zones, times)) in regions {
        s.print(&format!("{region}: {zones} zones, {times} times"));
    }
}

fn show_ctime(s: &mut Sum, t: i64) {
    let mut line = [0 as c_char; 64];
    let r = unsafe { libc::ctime_r(&raw const t, line.as_mut_ptr()) };
    if r.is_null() {
        s.add(format!("{t} no line, {}", errno()).as_bytes());
    } else {
        s.add(unsafe { text(r) }.as_bytes());
    }
}

fn lines_of_time() {
    let mut s = sum();
    for t in [
        0,
        -1,
        253_402_300_799,
        253_402_300_800,
        -62_135_596_800,
        -62_167_219_201,
        -99_999_999_999_999,
        i64::from(i32::MAX) * 31_556_952,
        i64::MAX,
        i64::MIN,
    ] {
        show_ctime(&mut s, t);
        let mut line = [0 as c_char; 64];
        let r = unsafe { libc::ctime_r(&raw const t, line.as_mut_ptr()) };
        println!(
            "ctime_r {t}: {:?}",
            (!r.is_null()).then(|| unsafe { text(r) })
        );
    }
    s.print("the ends of ctime_r()");
}

fn parsing_time() {
    let formats = [
        ("2024-02-29 12:34:56", "%Y-%m-%d %H:%M:%S"),
        ("24-02-29 12:34", "%y-%m-%d %H:%M"),
        ("69-1-1", "%y-%m-%d"),
        ("68-1-1", "%y-%m-%d"),
        ("Feb 29 01:02:03", "%b %d %H:%M:%S"),
        ("february 3", "%B %d"),
        ("Mon, 5 Mar 2001", "%a, %e %b %Y"),
        ("12:00:00 AM", "%I:%M:%S %p"),
        ("12:00:00 pm", "%r"),
        ("+0130", "%z"),
        ("-01:30", "%z"),
        ("+01", "%z"),
        ("Z", "%z"),
        ("+1500", "%z"),
        ("+0199", "%z"),
        ("060", "%j"),
        ("2024 060", "%Y %j"),
        ("25:00", "%H:%M"),
        ("3:7", "%H:%M"),
        ("12345", "%Y"),
        ("  2024", "%Y"),
        ("2024x", "%Y"),
        ("99", "%C"),
        ("20 24", "%C %y"),
        ("2024-13-01", "%F"),
        ("2024-01-32", "%F"),
        ("10%", "%d%%"),
        ("Tuesday", "%A"),
        ("Tue", "%A"),
        ("Tues", "%a"),
        ("1/2/03", "%D"),
        ("60", "%S"),
        ("61", "%S"),
        ("62", "%S"),
        ("", "%Y"),
        ("a", "b"),
        ("1 2", "%d%n%m"),
        ("5", "%u"),
        ("7", "%u"),
        ("0", "%w"),
        ("2024-01-01T00:00:00", "%Y-%m-%dT%T"),
    ];
    for (t, f) in formats {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_mday = 1;
        let (t, f) = (c(t), c(f));
        let end = unsafe { libc::strptime(t.as_ptr(), f.as_ptr(), &raw mut tm) };
        if end.is_null() {
            println!("strptime {t:?} {f:?}: no");
        } else {
            println!(
                "strptime {t:?} {f:?}: {} {}",
                end as usize - t.as_ptr() as usize,
                show_tm(&tm)
            );
        }
    }
}

fn patterns() {
    let mut r = Random(4);
    let p = [
        "a",
        "b",
        "*",
        "?",
        "[ab]",
        "[!a]",
        "[^b]",
        "[a-c]",
        "/",
        ".",
        "\\*",
        "\\",
        "[",
        "]",
        "ä",
        "[[:alpha:]]",
        "[[:digit:]]",
        "-",
        "[]a]",
        "[a-",
        "**",
        "A",
        "[[:upper:]]",
        "[[:lower:]]",
        "1",
        "[[.a.]]",
        "[ä-ö]",
        "[[.foo.]]",
        "[![.ab.]a]",
        "[[.a.]-c]",
        "[[=a=]]",
    ];
    let t = [
        "a", "b", "c", "/", ".", "*", "\\", "[", "]", "ä", "ö", "A", "1", "-", "",
    ];
    for locale in [c"C", c"C.UTF-8"] {
        unsafe { libc::setlocale(libc::LC_ALL, locale.as_ptr()) };
        let mut s = sum();
        for _ in 0..200_000 {
            let pattern: String = (0..1 + r.below(5)).map(|_| r.pick(&p)).collect();
            let word: String = (0..r.below(6)).map(|_| r.pick(&t)).collect();
            let flags = r.below(32) as c_int;
            // glibc looks for the end of a set behind a slash that nothing can match, and has its own idea of a hidden file in a directory.
            if (flags & libc::FNM_PATHNAME != 0 && pattern.contains('[') && pattern.contains('/'))
                || flags & 12 == 12
            {
                continue;
            }
            let v = unsafe { libc::fnmatch(c(&pattern).as_ptr(), c(&word).as_ptr(), flags) };
            let line = format!("{pattern} {word} {flags} {v}");
            if std::env::args().nth(1).as_deref() == Some("patterns") {
                println!("{line}");
            }
            s.add(line.as_bytes());
        }
        s.print(&format!("fnmatch in {locale:?}"));
    }
}

fn files(dir: &str) {
    let d = |s: &str| format!("{dir}/{s}");
    for p in [
        "one",
        "two/three",
        "two/.hidden",
        "four",
        "two/b1",
        "two/b2",
        "x[1]",
    ] {
        let p = d(p);
        std::fs::create_dir_all(
            std::path::Path::new(&p)
                .parent()
                .unwrap_or(std::path::Path::new("/")),
        )
        .unwrap_or_default();
        std::fs::write(&p, "text").unwrap_or_default();
    }
    for (target, link) in [
        ("one", "link"),
        ("two", "dir"),
        ("loop", "loop"),
        ("missing", "broken"),
        ("../../..", "two/up"),
        ("/", "root"),
        ("dir/three", "chain"),
    ] {
        std::os::unix::fs::symlink(target, d(link)).unwrap_or_default();
    }
    let show = |s: String| s.replace(dir, "DIR");
    for p in [
        "one",
        "link",
        "dir/three",
        "chain",
        "loop",
        "broken",
        "missing",
        "two/..",
        "two/../one",
        "one/",
        "one/..",
        "dir/",
        "root",
        "root/dev/../",
        "two/up/",
        ".//two/./b1",
        "",
    ] {
        let p = if p.is_empty() { String::new() } else { d(p) };
        clear();
        let r = unsafe { libc::realpath(c(&p).as_ptr(), null_mut()) };
        // How far up `up` leads depends on where we are.
        let e = if r.is_null() { errno() } else { 0 };
        println!("realpath {}: {} {e}", show(p), show(unsafe { text(r) }));
        unsafe { libc::free(r.cast()) };
    }
    for (p, flags) in [
        ("*", 0),
        ("two/*", 0),
        ("*/b?", 0),
        ("*/.*", 0),
        ("two/{b1,b2,three,no}", libc::GLOB_BRACE),
        ("{one,{two,four}}", libc::GLOB_BRACE),
        ("no*", 0),
        ("no*", libc::GLOB_NOCHECK),
        ("*", libc::GLOB_MARK),
        ("*/", 0),
        ("x\\[1\\]", 0),
        ("x[[]1]", 0),
        ("bro*", 0),
        ("one", 0),
        ("*", libc::GLOB_ONLYDIR),
        ("two//b*", 0),
        ("[", 0),
        ("two/[!b]*", 0),
    ] {
        let mut g: libc::glob_t = unsafe { std::mem::zeroed() };
        let r = unsafe { libc::glob(c(&d(p)).as_ptr(), flags, None, &raw mut g) };
        let found: Vec<String> = (0..if r == 0 { g.gl_pathc } else { 0 })
            .map(|i| show(unsafe { text(*g.gl_pathv.add(i)) }))
            .collect();
        println!("glob {p} {flags}: {r} {found:?}");
        unsafe { libc::globfree(&raw mut g) };
    }
    let handle = unsafe { libc::opendir(c(&d("two")).as_ptr()) };
    for round in 0..2 {
        let mut names = Vec::new();
        loop {
            let e = unsafe { libc::readdir(handle) };
            if e.is_null() {
                break;
            }
            names.push(unsafe { (text((*e).d_name.as_ptr()), (*e).d_type) });
        }
        names.sort();
        println!("readdir {round}: {names:?}");
        unsafe { libc::rewinddir(handle) };
    }
    unsafe { libc::closedir(handle) };
    for p in ["one", "missing"] {
        clear();
        println!(
            "opendir {p}: {} {}",
            unsafe { libc::opendir(c(&d(p)).as_ptr()) }.is_null(),
            errno()
        );
    }
    for t in ["aXXXXXX", "XXXXX", "XXXXXX.c"] {
        let t = c(&d(t));
        clear();
        let fd = unsafe {
            libc::mkostemps(
                t.as_ptr().cast_mut(),
                if t.to_bytes().ends_with(b"c") { 2 } else { 0 },
                libc::O_CLOEXEC,
            )
        };
        println!(
            "mkostemps: {} {}",
            fd >= 0,
            if fd < 0 { errno() } else { 0 }
        );
        unsafe { (libc::close(fd), libc::unlink(t.as_ptr())) };
    }
    let mode = |p: &str| {
        std::fs::symlink_metadata(d(p))
            .map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()))
            .unwrap_or(0)
    };
    for (p, flags) in [
        ("one", 0),
        ("link", 0),
        ("link", libc::AT_SYMLINK_NOFOLLOW),
        ("four", libc::AT_SYMLINK_NOFOLLOW),
        ("one", 0x4000),
    ] {
        clear();
        let r = unsafe { libc::fchmodat(libc::AT_FDCWD, c(&d(p)).as_ptr(), 0o600, flags) };
        println!(
            "fchmodat {p} {flags}: {r} {} {:o}",
            if r < 0 { errno() } else { 0 },
            mode(p)
        );
    }
    for (p, m, flags) in [
        ("one", libc::R_OK, 0),
        ("missing", 0, 0),
        ("broken", 0, libc::AT_SYMLINK_NOFOLLOW),
        ("one", libc::X_OK, libc::AT_EACCESS),
    ] {
        clear();
        let r = unsafe { libc::faccessat(libc::AT_FDCWD, c(&d(p)).as_ptr(), m, flags) };
        println!("faccessat {p}: {r} {}", if r < 0 { errno() } else { 0 });
    }
    let f = std::fs::File::create(d("space")).ok();
    if let Some(f) = f {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&f);
        println!(
            "posix_fallocate: {} {}",
            unsafe { libc::posix_fallocate(fd, 100, 5000) },
            f.metadata().map_or(0, |m| m.len())
        );
        println!(
            "posix_fallocate, wrong: {} {}",
            unsafe { libc::posix_fallocate(fd, 0, 0) },
            unsafe { libc::posix_fallocate(-1, 0, 1) }
        );
    }
    let mut v: libc::statvfs = unsafe { std::mem::zeroed() };
    println!(
        "statvfs: {} {} {} {} {:x}",
        unsafe { libc::statvfs(c(dir).as_ptr(), &raw mut v) },
        v.f_bsize,
        v.f_frsize,
        v.f_namemax,
        v.f_flag
    );
    let mut small = [0 as c_char; 3];
    clear();
    println!(
        "getcwd: {} {}",
        unsafe { libc::getcwd(small.as_mut_ptr(), 3) }.is_null(),
        errno()
    );
}

unsafe extern "C" {
    fn iconv_open(to: *const c_char, from: *const c_char) -> *mut c_void;
    fn iconv(
        cd: *mut c_void,
        i: *mut *mut c_char,
        il: *mut usize,
        o: *mut *mut c_char,
        ol: *mut usize,
    ) -> usize;
    fn iconv_close(cd: *mut c_void) -> c_int;
}

fn characters() {
    let mut r = Random(6);
    let mut s = sum();
    let sets = [
        "UTF-8",
        "utf8",
        "ANSI_X3.4-1968",
        "ISO-8859-1",
        "no-such-set",
    ];
    let parts: [&[u8]; 12] = [
        b"a",
        b"zz",
        "ä".as_bytes(),
        "€".as_bytes(),
        "😀".as_bytes(),
        b"\xff",
        b"\xc3",
        b"\xe2\x82",
        b"\xf0\x9f\x98",
        b"\xc0\x80",
        b"\xed\xa0\x80",
        b"\0",
    ];
    for to in sets {
        for from in sets {
            clear();
            let cd = unsafe { iconv_open(c(to).as_ptr(), c(from).as_ptr()) };
            if cd as usize == usize::MAX {
                println!("iconv_open {to} {from}: {}", errno());
                continue;
            }
            for _ in 0..5000 {
                let mut text: Vec<u8> = (0..r.below(6))
                    .flat_map(|_| r.pick(&parts).to_vec())
                    .collect();
                let mut out = [0_u8; 16];
                let (mut i, mut il) = (text.as_mut_ptr().cast::<c_char>(), text.len());
                let (mut o, mut ol) = (out.as_mut_ptr().cast::<c_char>(), r.below(17));
                clear();
                let n = unsafe { iconv(cd, &raw mut i, &raw mut il, &raw mut o, &raw mut ol) };
                s.add(
                    format!(
                        "{to} {from} {text:x?} {n} {} {il} {ol} {out:x?}",
                        if n == usize::MAX { errno() } else { 0 }
                    )
                    .as_bytes(),
                );
                // It remembers nothing of these.
                unsafe { iconv(cd, null_mut(), null_mut(), null_mut(), null_mut()) };
            }
            unsafe { iconv_close(cd) };
        }
    }
    s.print("iconv");
}

fn locales() {
    for name in [
        "C",
        "POSIX",
        "C.UTF-8",
        "",
        "en_US.UTF-8",
        "en_US.utf8",
        "en_US.UTF8",
        "de_DE.UTF-8",
        "de_DE",
        "zz_ZZ.UTF-8",
        "en_US.ISO-8859-1",
        "en_US.",
        "a/b",
    ] {
        clear();
        let l = unsafe { libc::newlocale(libc::LC_ALL_MASK, c(name).as_ptr(), null_mut()) };
        println!(
            "newlocale {name:?}: {} {}",
            !l.is_null(),
            if l.is_null() { errno() } else { 0 }
        );
    }
}

fn users() {
    let mut s = sum();
    unsafe {
        libc::setpwent();
        loop {
            let p = libc::getpwent();
            if p.is_null() {
                break;
            }
            s.add(
                format!(
                    "{} {} {} {} {} {} {}",
                    text((*p).pw_name),
                    text((*p).pw_passwd),
                    (*p).pw_uid,
                    (*p).pw_gid,
                    text((*p).pw_gecos),
                    text((*p).pw_dir),
                    text((*p).pw_shell)
                )
                .as_bytes(),
            );
        }
        libc::endpwent();
        libc::setgrent();
        loop {
            let g = libc::getgrent();
            if g.is_null() {
                break;
            }
            s.add(format!("{} {}", text((*g).gr_name), (*g).gr_gid).as_bytes());
            let mut m = (*g).gr_mem;
            while !(*m).is_null() {
                s.add(text(*m).as_bytes());
                m = m.add(1);
            }
        }
        libc::endgrent();
        s.print("getpwent, getgrent");
        for name in ["root", "nobody", "no-such-user", "messagebus", ""] {
            let mut p: libc::passwd = std::mem::zeroed();
            let mut found = null_mut();
            let mut b = [0 as c_char; 1024];
            let r = libc::getpwnam_r(
                c(name).as_ptr(),
                &raw mut p,
                b.as_mut_ptr(),
                1024,
                &raw mut found,
            );
            println!(
                "getpwnam_r {name}: {r} {}",
                if found.is_null() {
                    "none".to_owned()
                } else {
                    format!("{} {}", p.pw_uid, text(p.pw_dir))
                }
            );
            // If there is no such user glibc asks for more room by chance: when somebody else in the file needs it.
            if !found.is_null() {
                let r = libc::getpwnam_r(
                    c(name).as_ptr(),
                    &raw mut p,
                    b.as_mut_ptr(),
                    4,
                    &raw mut found,
                );
                println!("getpwnam_r {name}, small: {r} {}", found.is_null());
            }
            let mut list = [0; 64];
            let mut n = 64;
            let r = libc::getgrouplist(c(name).as_ptr(), 12345, list.as_mut_ptr(), &raw mut n);
            // The user's own group comes from a module.
            println!(
                "getgrouplist {name}: {} {}",
                r == n,
                list[..n as usize].contains(&12345)
            );
        }
    }
}

extern "C" fn count(_: c_int) {
    HANDLED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}
static HANDLED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn signals() {
    unsafe {
        println!(
            "SIGRTMIN {} SIGRTMAX {}",
            libc::SIGRTMIN(),
            libc::SIGRTMAX()
        );
        let mut all: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&raw mut all);
        println!(
            "sigfillset {:?}",
            (1..=64)
                .filter(|s| libc::sigismember(&raw const all, *s) == 0)
                .collect::<Vec<_>>()
        );
        for sig in [0, 1, 32, 33, 64, 65] {
            clear();
            println!(
                "sigaddset {sig}: {} {}",
                libc::sigaddset(&raw mut all, sig),
                errno()
            );
        }
        let mut a: libc::sigaction = std::mem::zeroed();
        a.sa_sigaction = count as extern "C" fn(c_int) as usize;
        a.sa_flags = libc::SA_RESTART;
        println!(
            "sigaction {}",
            libc::sigaction(libc::SIGUSR1, &raw const a, null_mut())
        );
        for _ in 0..3 {
            libc::raise(libc::SIGUSR1);
        }
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGUSR1, null(), &raw mut old);
        println!(
            "handled {} {} {:x}",
            HANDLED.load(std::sync::atomic::Ordering::Relaxed),
            old.sa_sigaction == a.sa_sigaction,
            old.sa_flags
        );
        clear();
        println!(
            "sigaction 33: {} {}",
            libc::sigaction(33, &raw const a, null_mut()),
            errno()
        );
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        libc::sigaddset(&raw mut set, libc::SIGUSR2);
        libc::sigprocmask(libc::SIG_BLOCK, &raw const set, null_mut());
        libc::raise(libc::SIGUSR2);
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let r = libc::sigtimedwait(
            &raw const set,
            &raw mut info,
            &libc::timespec {
                tv_sec: 1,
                tv_nsec: 0,
            },
        );
        println!("sigtimedwait {r} {} {}", info.si_signo, info.si_code);
        libc::sigqueue(
            libc::getpid(),
            libc::SIGUSR2,
            libc::sigval {
                sival_ptr: 77 as *mut c_void,
            },
        );
        let r = libc::sigwaitinfo(&raw const set, &raw mut info);
        println!(
            "sigqueue {r} {} {} {}",
            info.si_code,
            info.si_pid() == libc::getpid(),
            info.si_value().sival_ptr as usize
        );
        clear();
        let r = libc::sigtimedwait(
            &raw const set,
            &raw mut info,
            &libc::timespec {
                tv_sec: 0,
                tv_nsec: 1000,
            },
        );
        println!("sigtimedwait, nothing: {r} {}", errno());
    }
}

/// What goes wrong when something is written or closed, which nobody sees who does not look.
fn errors() {
    extern "C" fn nothing(_: c_int) {}
    let show = |what: &str, r: isize| println!("{what}: {r} {}", if r < 0 { errno() } else { 0 });
    let handle = |s: c_int, f: usize, flags: c_int| unsafe {
        let mut a: libc::sigaction = std::mem::zeroed();
        a.sa_sigaction = f;
        a.sa_flags = flags;
        libc::sigaction(s, &raw const a, null_mut())
    };
    let alarm = |usec: i64| unsafe {
        let once = libc::itimerval {
            it_interval: std::mem::zeroed(),
            it_value: libc::timeval {
                tv_sec: 0,
                tv_usec: usec,
            },
        };
        libc::setitimer(libc::ITIMER_REAL, &raw const once, null_mut())
    };
    let pipe = |flags: c_int| {
        let mut p = [-1; 2];
        assert_eq!(
            unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC | flags) },
            0
        );
        p
    };
    let data = vec![b'x'; 200_000];
    let p = data.as_ptr().cast::<c_void>();
    unsafe {
        let read_only = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        let full = libc::open(c"/dev/full".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        let v = [libc::iovec {
            iov_base: p.cast_mut(),
            iov_len: 10,
        }; 2];
        for (name, fd) in [
            ("none", -1),
            ("no such", 9_999),
            ("read only", read_only),
            ("full", full),
        ] {
            show(&format!("write to {name}"), libc::write(fd, p, 10));
            show("nothing", libc::write(fd, p, 0));
            show("writev", libc::writev(fd, v.as_ptr(), 2));
            show("pwrite", libc::pwrite(fd, p, 10, 5));
            show("pwritev", libc::pwritev(fd, v.as_ptr(), 2, 5));
            show("send", libc::send(fd, p, 10, 0));
            show("fsync", libc::fsync(fd) as isize);
            show("fdatasync", libc::fdatasync(fd) as isize);
            show("ftruncate", libc::ftruncate(fd, 0) as isize);
            show("fallocate", libc::fallocate(fd, 0, 0, 10) as isize);
            show("posix_fallocate", libc::posix_fallocate(fd, 0, 10) as isize);
            show("dup2", libc::dup2(fd, 9_998).signum() as isize);
            show("dup3", libc::dup3(fd, fd, 0) as isize);
        }
        show("bad address", libc::write(full, 1 as *const c_void, 10));
        let [r, w] = pipe(0);
        show(
            "bad address for a pipe",
            libc::write(w, 1 as *const c_void, 10),
        );
        show("negative offset", libc::pwrite(full, p, 10, -1));
        show("too many parts", libc::writev(w, v.as_ptr(), 100_000));
        show("sync a pipe", libc::fsync(w) as isize);
        // A close is the end of the number, whatever it returns.
        clear();
        show("close", libc::close(r) as isize);
        println!("errno afterwards: {}", errno());
        show("close twice", libc::close(r) as isize);
        show("close none", libc::close(-1) as isize);
        show("close_range", libc::close_range(5, 4, 0) as isize);
        handle(libc::SIGPIPE, libc::SIG_IGN, 0);
        show("nobody reads", libc::write(w, p, 10));
        show("nobody reads, writev", libc::writev(w, v.as_ptr(), 2));
        libc::close(w);
        let mut s = [-1; 2];
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            0,
            s.as_mut_ptr(),
        );
        libc::close(s[1]);
        show("nobody at the socket", libc::send(s[0], p, 10, 0));
        show(
            "nor with MSG_NOSIGNAL",
            libc::send(s[0], p, 10, libc::MSG_NOSIGNAL),
        );
        libc::close(s[0]);

        let [r, w] = pipe(libc::O_NONBLOCK);
        let mut sent = Vec::new();
        loop {
            let n = libc::write(w, p, data.len());
            sent.push(n);
            if n < 0 {
                break;
            }
        }
        println!("without waiting: {sent:?} {}", errno());
        libc::close(r);
        libc::close(w);

        // A signal ends a wait, unless something is written already.
        handle(libc::SIGALRM, nothing as extern "C" fn(c_int) as usize, 0);
        let [r, w] = pipe(0);
        alarm(50_000);
        show("cut short after a part", libc::write(w, p, data.len()));
        alarm(50_000);
        show("cut short", libc::write(w, p, 10));
        let mut b = vec![0_u8; 100_000];
        while libc::read(r, b.as_mut_ptr().cast(), b.len()) == b.len() as isize {}
        alarm(50_000);
        show("read cut short", libc::read(r, b.as_mut_ptr().cast(), 10));
        alarm(50_000);
        let mut wait = libc::pollfd {
            fd: r,
            events: libc::POLLIN,
            revents: 0,
        };
        show(
            "poll cut short",
            libc::poll(&raw mut wait, 1, 5_000) as isize,
        );
        // With SA_RESTART it goes on.
        handle(
            libc::SIGALRM,
            nothing as extern "C" fn(c_int) as usize,
            libc::SA_RESTART,
        );
        alarm(50_000);
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            libc::write(w, c"late".as_ptr().cast(), 4)
        });
        show("read goes on", libc::read(r, b.as_mut_ptr().cast(), 10));
        writer.join().unwrap();
        libc::close(r);
        libc::close(w);
        handle(libc::SIGALRM, libc::SIG_DFL, 0);

        // A file that may not grow.
        let pid = libc::fork();
        if pid == 0 {
            let limit = libc::rlimit {
                rlim_cur: 15,
                rlim_max: 15,
            };
            libc::setrlimit(libc::RLIMIT_FSIZE, &raw const limit);
            handle(libc::SIGXFSZ, libc::SIG_IGN, 0);
            let fd = libc::memfd_create(c"limited".as_ptr(), 0);
            let (a, b) = (libc::write(fd, p, 20), libc::write(fd, p, 20));
            libc::_exit(c_int::from(!(a == 15 && b == -1 && errno() == libc::EFBIG)));
        }
        let mut status = -1;
        libc::waitpid(pid, &raw mut status, 0);
        println!("a limit for files: {status}");
        // SIGPIPE ends a program that does not ask for anything else.
        let pid = libc::fork();
        if pid == 0 {
            handle(libc::SIGPIPE, libc::SIG_DFL, 0);
            let [r, w] = pipe(0);
            libc::close(r);
            libc::write(w, p, 10);
            libc::_exit(0);
        }
        libc::waitpid(pid, &raw mut status, 0);
        println!("SIGPIPE: {status}");

        // Whoever looks only at the end has to see it there.
        extern "C" {
            fn fileno(f: *mut libc::FILE) -> c_int;
        }
        for flush in [true, false] {
            let f = libc::fdopen(libc::dup(full), c"w".as_ptr());
            println!("a stream: {}", fileno(f) > 0);
            libc::fputs(c"text".as_ptr(), f);
            if flush {
                clear();
                println!(
                    "fflush: {} {}, ferror: {}",
                    libc::fflush(f),
                    errno(),
                    libc::ferror(f) != 0
                );
                println!("once more: {}", libc::ferror(f) != 0);
            } else {
                clear();
                println!("fclose: {} {}", libc::fclose(f), errno());
            }
        }
        let f = libc::fdopen(libc::dup(full), c"w".as_ptr());
        libc::close(fileno(f));
        clear();
        println!("fclose of what is closed: {} {}", libc::fclose(f), errno());
        for fd in [read_only, full, 9_998] {
            libc::close(fd);
        }
        handle(libc::SIGPIPE, libc::SIG_DFL, 0);
    }
}

fn processes() {
    use std::process::Command;
    unsafe {
        libc::setenv(
            c"PATH".as_ptr(),
            c(&std::env::var("PATH").unwrap_or_default()).as_ptr(),
            1,
        )
    };
    println!(
        "Command {:?}",
        Command::new("sh")
            .args(["-c", "echo out; exit 3"])
            .output()
            .map(|o| (o.status.code(), o.stdout))
    );
    println!(
        "missing {:?}",
        Command::new("/no/such/program")
            .output()
            .map_err(|e| e.raw_os_error())
    );
    println!(
        "missing {:?}",
        Command::new("no-such-program")
            .output()
            .map_err(|e| e.raw_os_error())
    );
    println!(
        "directory {:?}",
        Command::new("/").output().map_err(|e| e.raw_os_error())
    );
    unsafe {
        let mut actions: libc::posix_spawn_file_actions_t = std::mem::zeroed();
        libc::posix_spawn_file_actions_init(&raw mut actions);
        let mut fds = [0; 2];
        libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC);
        libc::posix_spawn_file_actions_addopen(
            &raw mut actions,
            0,
            c"/dev/null".as_ptr(),
            libc::O_RDONLY,
            0,
        );
        libc::posix_spawn_file_actions_adddup2(&raw mut actions, fds[1], 1);
        let mut attr: libc::posix_spawnattr_t = std::mem::zeroed();
        libc::posix_spawnattr_init(&raw mut attr);
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        libc::sigaddset(&raw mut set, libc::SIGTERM);
        libc::posix_spawnattr_setsigmask(&raw mut attr, &raw const set);
        libc::posix_spawnattr_setpgroup(&raw mut attr, 0);
        libc::posix_spawnattr_setflags(
            &raw mut attr,
            (libc::POSIX_SPAWN_SETSIGMASK | libc::POSIX_SPAWN_SETPGROUP) as _,
        );
        let argv = [
            c"sh".as_ptr(),
            c"-c".as_ptr(),
            c"grep SigBlk /proc/self/status; ps -o pgid= $$ >/dev/null 2>&1; echo $X".as_ptr(),
            null(),
        ];
        let path = c(&format!(
            "PATH={}",
            std::env::var("PATH").unwrap_or_default()
        ));
        let envp = [c"X=yes".as_ptr(), path.as_ptr(), null()];
        let mut pid = 0;
        let r = libc::posix_spawnp(
            &raw mut pid,
            c"sh".as_ptr(),
            &raw const actions,
            &raw const attr,
            argv.as_ptr().cast(),
            envp.as_ptr().cast(),
        );
        libc::close(fds[1]);
        let mut out = String::new();
        let _ = std::io::Read::read_to_string(
            &mut <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fds[0]),
            &mut out,
        );
        let mut status = 0;
        libc::waitpid(pid, &raw mut status, 0);
        println!("posix_spawnp {r} {status} {out:?}");
        libc::posix_spawn_file_actions_addclose(&raw mut actions, 1000);
        libc::posix_spawn_file_actions_adddup2(&raw mut actions, 999, 1);
        println!(
            "posix_spawnp, bad descriptor: {}",
            libc::posix_spawnp(
                &raw mut pid,
                c"sh".as_ptr(),
                &raw const actions,
                null(),
                argv.as_ptr().cast(),
                envp.as_ptr().cast()
            )
        );
        libc::posix_spawn_file_actions_destroy(&raw mut actions);
        let pid = libc::fork();
        if pid == 0 {
            let v: Vec<u32> = (0..100_000).collect();
            libc::_exit(if v.len() == 100_000 { 7 } else { 8 });
        }
        libc::waitpid(pid, &raw mut status, 0);
        println!("fork {}", libc::WEXITSTATUS(status));
        extern "C" fn child(arg: *mut c_void) -> c_int {
            arg as usize as c_int
        }
        let mut stack = vec![0_u8; 65_536];
        let pid = libc::clone(
            child,
            stack.as_mut_ptr().add(65_536).cast(),
            libc::SIGCHLD,
            9 as *mut c_void,
        );
        libc::waitpid(pid, &raw mut status, 0);
        println!("clone {}", libc::WEXITSTATUS(status));
        println!("getpriority {}", libc::getpriority(libc::PRIO_PROCESS, 0));
        for (name, what) in [
            ("ONLN", libc::_SC_NPROCESSORS_ONLN),
            ("CONF", libc::_SC_NPROCESSORS_CONF),
            ("PAGESIZE", libc::_SC_PAGESIZE),
            ("PHYS", libc::_SC_PHYS_PAGES),
            ("ARG_MAX", libc::_SC_ARG_MAX),
            ("OPEN_MAX", libc::_SC_OPEN_MAX),
            ("NGROUPS", libc::_SC_NGROUPS_MAX),
            ("HOST", libc::_SC_HOST_NAME_MAX),
            ("CLK_TCK", libc::_SC_CLK_TCK),
            ("GETPW", libc::_SC_GETPW_R_SIZE_MAX),
            ("IOV", libc::_SC_IOV_MAX),
            ("LOGIN", libc::_SC_LOGIN_NAME_MAX),
            ("VERSION", libc::_SC_VERSION),
            ("JOB_CONTROL", libc::_SC_JOB_CONTROL),
            ("SAVED_IDS", libc::_SC_SAVED_IDS),
            ("CLOCK_SELECTION", libc::_SC_CLOCK_SELECTION),
            ("CPUTIME", libc::_SC_CPUTIME),
            ("FSYNC", libc::_SC_FSYNC),
            ("MAPPED_FILES", libc::_SC_MAPPED_FILES),
            ("MEMLOCK", libc::_SC_MEMLOCK),
            ("MEMLOCK_RANGE", libc::_SC_MEMLOCK_RANGE),
            ("MEMORY_PROTECTION", libc::_SC_MEMORY_PROTECTION),
            ("MESSAGE_PASSING", libc::_SC_MESSAGE_PASSING),
            ("MONOTONIC_CLOCK", libc::_SC_MONOTONIC_CLOCK),
            ("PRIORITY_SCHEDULING", libc::_SC_PRIORITY_SCHEDULING),
            ("READER_WRITER_LOCKS", libc::_SC_READER_WRITER_LOCKS),
            ("REALTIME_SIGNALS", libc::_SC_REALTIME_SIGNALS),
            ("THREAD_ATTR_STACKSIZE", libc::_SC_THREAD_ATTR_STACKSIZE),
            ("THREAD_CPUTIME", libc::_SC_THREAD_CPUTIME),
            ("THREADS", libc::_SC_THREADS),
            ("TIMEOUTS", libc::_SC_TIMEOUTS),
            ("TIMERS", libc::_SC_TIMERS),
            ("KEYS", libc::_SC_THREAD_KEYS_MAX),
            ("ITERATIONS", libc::_SC_THREAD_DESTRUCTOR_ITERATIONS),
            ("bad", 99_999),
        ] {
            println!("sysconf {name} {}", libc::sysconf(what));
        }
    }
}

/// Values that threads have for a key, and what becomes of them.
fn keys() {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Barrier;
    static RUNS: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
    static AGAIN: AtomicU32 = AtomicU32::new(0);
    unsafe extern "C" fn once(_: *mut c_void) {
        RUNS[0].fetch_add(1, Ordering::Relaxed);
    }
    unsafe extern "C" fn always(v: *mut c_void) {
        RUNS[1].fetch_add(1, Ordering::Relaxed);
        unsafe { libc::pthread_setspecific(AGAIN.load(Ordering::Relaxed), v) };
    }
    unsafe extern "C" fn never(_: *mut c_void) {
        RUNS[2].fetch_add(1, Ordering::Relaxed);
    }
    let value = |n: usize| n as *const c_void;
    unsafe {
        let mut all = Vec::new();
        let last = loop {
            let mut key = 0;
            let r = libc::pthread_key_create(&raw mut key, Some(once));
            if r != 0 {
                break r;
            }
            all.push(key);
        };
        // Some are taken by the C library, or by Rust.
        println!("keys: {} {last}", all.len() > 1000);
        // Rust wants one for its own threads.
        for key in all.split_off(all.len() - 8) {
            libc::pthread_key_delete(key);
        }
        for key in &all {
            assert_eq!(libc::pthread_setspecific(*key, value(*key as usize + 1)), 0);
        }
        println!(
            "each has its own: {}",
            all.iter()
                .all(|key| libc::pthread_getspecific(*key) as usize == *key as usize + 1)
        );
        let n = all.len();
        let used = all.clone();
        std::thread::spawn(move || {
            assert!(used
                .iter()
                .all(|key| libc::pthread_getspecific(*key).is_null()));
            for key in used.iter().step_by(2) {
                libc::pthread_setspecific(*key, value(1));
            }
        })
        .join()
        .unwrap();
        println!(
            "destructors: {}",
            RUNS[0].load(Ordering::Relaxed) as usize == n.div_ceil(2)
        );
        // A new key may get the number of an old one, and has nothing in any thread.
        let (one, other) = (Barrier::new(2), Barrier::new(2));
        let theirs = all.clone();
        std::thread::scope(|s| {
            let of_thread = s.spawn(|| {
                let set = theirs
                    .iter()
                    .filter(|key| libc::pthread_setspecific(**key, value(7)) == 0)
                    .count();
                one.wait();
                other.wait();
                let left = theirs
                    .iter()
                    .filter(|key| !libc::pthread_getspecific(**key).is_null())
                    .count();
                (set == theirs.len(), left)
            });
            one.wait();
            let deleted = all
                .iter()
                .filter(|key| libc::pthread_key_delete(**key) == 0)
                .count();
            println!(
                "deleted: {}, and once more: {}",
                deleted == n,
                libc::pthread_key_delete(all[0])
            );
            println!(
                "without a key: {} {:?} {}",
                libc::pthread_setspecific(all[0], value(1)),
                libc::pthread_getspecific(all[0]),
                libc::pthread_setspecific(99_999, value(1))
            );
            let mut key = 0;
            for old in &mut all {
                assert_eq!(libc::pthread_key_create(&raw mut key, Some(never)), 0);
                *old = key;
            }
            println!(
                "new ones are empty: {}",
                all.iter()
                    .all(|key| libc::pthread_getspecific(*key).is_null())
            );
            other.wait();
            println!("in the other thread: {:?}", of_thread.join().unwrap());
        });
        for key in &all[1..] {
            libc::pthread_key_delete(*key);
        }
        let mut key = 0;
        libc::pthread_key_create(&raw mut key, Some(always));
        AGAIN.store(key, Ordering::Relaxed);
        std::thread::spawn(move || libc::pthread_setspecific(key, value(1)))
            .join()
            .unwrap();
        libc::pthread_key_delete(key);
        libc::pthread_key_delete(all[0]);
        println!(
            "again and again: {}, never: {}",
            RUNS[1].load(Ordering::Relaxed),
            RUNS[2].load(Ordering::Relaxed)
        );
    }
}

/// What a child has of the thread that has made it, and of the others.
fn forks() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static ORDER: AtomicU64 = AtomicU64::new(0);
    macro_rules! hook {
        ($($name:ident $n:literal;)*) => {$(
            unsafe extern "C" fn $name() {
                ORDER.store(ORDER.load(Ordering::Relaxed) * 10 + $n, Ordering::Relaxed);
            }
        )*};
    }
    hook! { before1 1; before2 2; parent1 3; parent2 4; child1 5; child2 6; }
    /// Runs in the child, which ends with what it returns.
    fn child(f: impl FnOnce() -> c_int) -> String {
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            let r = f();
            unsafe { libc::_exit(r) };
        }
        let mut status = -1;
        unsafe { libc::waitpid(pid, &raw mut status, 0) };
        format!("{} {}", libc::WIFEXITED(status), libc::WEXITSTATUS(status))
    }
    unsafe {
        println!(
            "atfork: {}",
            libc::pthread_atfork(Some(before1), Some(parent1), Some(child1))
        );
        println!(
            "atfork: {}",
            libc::pthread_atfork(Some(before2), Some(parent2), Some(child2))
        );
        println!(
            "order in the child: {}",
            child(|| c_int::from(ORDER.load(Ordering::Relaxed) != 2156))
        );
        println!("order in the parent: {}", ORDER.load(Ordering::Relaxed));

        // From a thread that is not the first, with locks in its hands.
        std::thread::spawn(|| {
            for kind in [
                libc::PTHREAD_MUTEX_NORMAL,
                libc::PTHREAD_MUTEX_RECURSIVE,
                libc::PTHREAD_MUTEX_ERRORCHECK,
            ] {
                let mut attr: libc::pthread_mutexattr_t = std::mem::zeroed();
                libc::pthread_mutexattr_init(&raw mut attr);
                libc::pthread_mutexattr_settype(&raw mut attr, kind);
                let mut mutex: libc::pthread_mutex_t = std::mem::zeroed();
                let m = &raw mut mutex;
                libc::pthread_mutex_init(m, &raw const attr);
                libc::pthread_mutex_lock(m);
                println!(
                    "mutex of kind {kind}, locked again: {}",
                    child(|| libc::pthread_mutex_trylock(m))
                );
                println!("unlocked: {}", child(|| libc::pthread_mutex_unlock(m)));
                println!(
                    "locked and unlocked by a thread of the child: {}",
                    child(|| {
                        let m = m as usize;
                        let theirs =
                            std::thread::spawn(move || libc::pthread_mutex_trylock(m as *mut _))
                                .join()
                                .unwrap();
                        theirs + 100 * c_int::from(libc::pthread_mutex_destroy(m as *mut _) != 0)
                    })
                );
                libc::pthread_mutex_unlock(m);
            }
            let mut key = 0;
            libc::pthread_key_create(&raw mut key, None);
            libc::pthread_setspecific(key, 5 as *const c_void);
            let me = libc::pthread_self();
            println!(
                "the child is this thread: {}",
                child(|| {
                    let same = libc::pthread_equal(me, libc::pthread_self()) != 0
                        && libc::pthread_getspecific(key) as usize == 5;
                    let first = libc::syscall(libc::SYS_gettid) == c_long::from(libc::getpid());
                    c_int::from(!(same && first))
                })
            );
            println!(
                "with threads of its own: {}",
                child(|| {
                    let sum: i32 = (0..20)
                        .map(|i| std::thread::spawn(move || i))
                        .map(|t| t.join().unwrap())
                        .sum();
                    sum - 190
                })
            );
            println!(
                "a child of a child: {}",
                child(|| c_int::from(child(|| 7) != "true 7"))
            );
            println!("alarms stay: {}", {
                libc::alarm(100);
                let r = child(|| libc::alarm(0) as c_int);
                libc::alarm(0);
                r
            });
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigaddset(&raw mut set, libc::SIGUSR1);
            libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, null_mut());
            libc::pthread_kill(libc::pthread_self(), libc::SIGUSR1);
            println!(
                "blocked signals stay blocked, and what waits stays here: {}",
                child(|| {
                    let (mut now, mut waits): (libc::sigset_t, libc::sigset_t) =
                        (std::mem::zeroed(), std::mem::zeroed());
                    libc::pthread_sigmask(libc::SIG_BLOCK, null(), &raw mut now);
                    libc::sigpending(&raw mut waits);
                    libc::sigismember(&raw const now, libc::SIGUSR1) * 2
                        + libc::sigismember(&raw const waits, libc::SIGUSR1)
                })
            );
            let mut s = 0;
            println!(
                "here it waits: {} {s}",
                libc::sigwait(&raw const set, &raw mut s)
            );
        })
        .join()
        .unwrap();
    }
}

fn threads() {
    keys();
    forks();
    use std::sync::{mpsc, Arc, Barrier, Condvar, Mutex};
    std::thread_local!(static LOCAL: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) });
    let total = Arc::new(Mutex::new(0_u64));
    let barrier = Arc::new(Barrier::new(8));
    for _ in 0..200 {
        let all: Vec<_> = (0..8_u32)
            .map(|i| {
                let (total, barrier) = (Arc::clone(&total), Arc::clone(&barrier));
                std::thread::Builder::new()
                    .name(format!("t{i}"))
                    .stack_size(65_536)
                    .spawn(move || {
                        barrier.wait();
                        let mut v = Vec::new();
                        for k in 0..200_u32 {
                            v.push(vec![k as u8; (k * 37 % 5000) as usize]);
                            if k % 3 == 0 {
                                v.swap_remove(k as usize / 2 % v.len());
                            }
                            LOCAL.with(|l| l.borrow_mut().push(k));
                        }
                        assert!(
                            v.iter().all(|b| b.iter().all(|x| *x == b[0])),
                            "a block was given out twice"
                        );
                        *total.lock().unwrap() += LOCAL
                            .with(|l| l.borrow().iter().map(|k| u64::from(*k)).sum::<u64>())
                            + u64::from(i);
                        std::thread::current().name().map(str::to_owned)
                    })
                    .unwrap()
            })
            .collect();
        for (i, t) in all.into_iter().enumerate() {
            assert_eq!(t.join().unwrap(), Some(format!("t{i}")));
        }
    }
    println!("threads: {}", total.lock().unwrap());
    let (tx, rx) = mpsc::channel();
    for i in 0..500 {
        let tx = tx.clone();
        // Nobody joins these.
        std::thread::spawn(move || tx.send(i).unwrap());
    }
    drop(tx);
    println!("detached threads: {}", rx.iter().sum::<i32>());
    let pair = Arc::new((Mutex::new(false), Condvar::new()));
    let other = Arc::clone(&pair);
    let t = std::thread::spawn(move || {
        *other.0.lock().unwrap() = true;
        other.1.notify_all();
    });
    let mut done = pair.0.lock().unwrap();
    while !*done {
        done = pair.1.wait(done).unwrap();
    }
    drop(done);
    t.join().unwrap();
    println!("condition: true");
    let wrong = libc::timespec {
        tv_sec: 4_000_000_000,
        tv_nsec: -1,
    };
    unsafe {
        let mut attr: libc::pthread_attr_t = std::mem::zeroed();
        libc::pthread_attr_init(&raw mut attr);
        for state in [
            libc::PTHREAD_CREATE_DETACHED,
            libc::PTHREAD_CREATE_JOINABLE,
            2,
            -1,
        ] {
            println!(
                "detached {state}: {}",
                libc::pthread_attr_setdetachstate(&raw mut attr, state)
            );
        }
        let mut attr: libc::pthread_condattr_t = std::mem::zeroed();
        libc::pthread_condattr_init(&raw mut attr);
        for clock in [
            libc::CLOCK_REALTIME,
            libc::CLOCK_MONOTONIC,
            libc::CLOCK_PROCESS_CPUTIME_ID,
            libc::CLOCK_BOOTTIME,
            99,
        ] {
            println!(
                "condition with clock {clock}: {}",
                libc::pthread_condattr_setclock(&raw mut attr, clock)
            );
        }
        let mut mutex = libc::PTHREAD_MUTEX_INITIALIZER;
        let m = &raw mut mutex;
        println!(
            "time that is none: {} {} {}",
            libc::pthread_mutex_timedlock(m, &raw const wrong),
            libc::pthread_mutex_timedlock(m, &raw const wrong),
            libc::pthread_mutex_unlock(m)
        );
        let mut lock = libc::PTHREAD_RWLOCK_INITIALIZER;
        let l = &raw mut lock;
        println!(
            "lock twice: {} {} {} {} {} {}",
            libc::pthread_rwlock_wrlock(l),
            libc::pthread_rwlock_wrlock(l),
            libc::pthread_rwlock_rdlock(l),
            libc::pthread_rwlock_unlock(l),
            libc::pthread_rwlock_rdlock(l),
            libc::pthread_rwlock_rdlock(l)
        );
        // It is still there when it is asked for.
        let (tx, rx) = mpsc::channel::<()>();
        let t =
            std::os::unix::thread::JoinHandleExt::into_pthread_t(std::thread::spawn(move || {
                let _ = rx.recv();
            }));
        println!(
            "detach and join: {} {} {}",
            libc::pthread_detach(t),
            libc::pthread_detach(t),
            libc::pthread_join(t, null_mut())
        );
        drop(tx);
    }
    for name in [
        c"",
        c"fifteen letters",
        c"sixteen letters.",
        c"with\nnewline",
    ] {
        let me = unsafe { libc::pthread_self() };
        let set = unsafe { libc::pthread_setname_np(me, name.as_ptr()) };
        for size in [15, 16, 64] {
            let mut b = [b'#' as c_char; 64];
            let n = unsafe { libc::pthread_getname_np(me, b.as_mut_ptr(), size) };
            println!(
                "name {name:?} {set} {size}: {n} {:?}",
                (n == 0).then(|| unsafe { CStr::from_ptr(b.as_ptr()) })
            );
        }
    }
    // The child has the allocator in the state in which another thread was using it.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let busy: Vec<_> = (0..4)
        .map(|_| {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut n = 0_usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    n += vec![1_u8; 10 + n % 3000].len() % 2;
                }
                n
            })
        })
        .collect();
    let mut good = 0;
    for _ in 0..500 {
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            let v: Vec<Vec<u8>> = (0..50).map(|i| vec![i; 100 * usize::from(i)]).collect();
            let t = std::thread::spawn(move || v.iter().map(Vec::len).sum::<usize>());
            unsafe { libc::_exit(i32::from(t.join().ok() != Some(122_500))) };
        }
        let mut status = -1;
        unsafe { libc::waitpid(pid, &raw mut status, 0) };
        good += i32::from(status == 0);
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for t in busy {
        let _ = t.join();
    }
    println!("children of a process with threads: {good}");
    if cfg!(panic = "unwind") {
        std::panic::set_hook(Box::new(|_| {}));
        println!(
            "caught {:?}",
            std::panic::catch_unwind(|| panic!("text"))
                .map_err(|e| e.downcast_ref::<&str>().copied())
        );
        println!(
            "caught in thread {:?}",
            std::thread::spawn(|| panic!("other"))
                .join()
                .map(|()| 0)
                .map_err(|e| e.downcast_ref::<&str>().copied())
        );
        let _ = std::panic::take_hook();
    }
}

fn allocations() {
    let mut r = Random(5);
    let mut live: Vec<(*mut u8, usize, u8)> = Vec::new();
    let check = |(p, n, b): (*mut u8, usize, u8)| unsafe {
        assert!(
            std::slice::from_raw_parts(p, n).iter().all(|x| *x == b),
            "a block changed"
        )
    };
    for i in 0..300_000_u32 {
        let size = match r.below(20) {
            0 => r.below(300_000),
            1..=4 => r.below(9000),
            _ => r.below(400),
        };
        let b = i as u8;
        unsafe {
            match r.below(if live.len() > 3000 { 6 } else { 9 }) {
                0..=3 if !live.is_empty() => {
                    let e = live.swap_remove(r.below(live.len()));
                    check(e);
                    libc::free(e.0.cast());
                }
                4 | 5 if !live.is_empty() => {
                    let k = r.below(live.len());
                    let e = live[k];
                    let p = libc::realloc(e.0.cast(), size.max(1)).cast::<u8>();
                    let n = e.1.min(size.max(1));
                    check((p, n, e.2));
                    p.write_bytes(b, size.max(1));
                    live[k] = (p, size.max(1), b);
                }
                6 => {
                    let p = libc::calloc(size / 8 + 1, 8).cast::<u8>();
                    check((p, (size / 8 + 1) * 8, 0));
                    p.write_bytes(b, size);
                    live.push((p, size, b));
                }
                7 => {
                    let align = 8 << r.below(12);
                    let mut p = null_mut();
                    assert_eq!(libc::posix_memalign(&raw mut p, align, size), 0);
                    assert!((p as usize).is_multiple_of(align), "not aligned");
                    p.cast::<u8>().write_bytes(b, size);
                    live.push((p.cast(), size, b));
                }
                _ => {
                    let p = libc::malloc(size).cast::<u8>();
                    assert!(
                        (p as usize).is_multiple_of(16)
                            && libc::malloc_usable_size(p.cast()) >= size,
                        "malloc"
                    );
                    p.write_bytes(b, size);
                    live.push((p, size, b));
                }
            }
        }
    }
    for e in live {
        check(e);
        unsafe { libc::free(e.0.cast()) };
    }
    clear();
    println!(
        "malloc: {} {}",
        unsafe { libc::malloc(usize::MAX / 2) }.is_null(),
        errno()
    );
    clear();
    println!(
        "calloc: {} {}",
        unsafe { libc::calloc(usize::MAX / 2, 4) }.is_null(),
        errno()
    );
}

fn environment() {
    unsafe {
        for (name, value, overwrite) in [
            ("A", "1", 1),
            ("A", "2", 0),
            ("A", "3", 1),
            ("", "x", 1),
            ("A=B", "x", 1),
            ("LONG", &"x".repeat(5000), 1),
        ] {
            clear();
            let r = libc::setenv(c(name).as_ptr(), c(value).as_ptr(), overwrite);
            println!(
                "setenv {name:?}: {r} {} {}",
                if r < 0 { errno() } else { 0 },
                text(libc::getenv(c(name).as_ptr())).len()
            );
        }
        for i in 0..200 {
            libc::setenv(c(&format!("V{i}")).as_ptr(), c("v").as_ptr(), 1);
        }
        for i in (0..200).step_by(2) {
            libc::unsetenv(c(&format!("V{i}")).as_ptr());
        }
        println!(
            "variables: {}",
            std::env::vars()
                .filter(|(k, _)| k.starts_with('V') && k[1..].parse::<u32>().is_ok())
                .count()
        );
        println!("getenv {}", text(libc::getenv(c"A".as_ptr())));
    }
}

fn terminals() {
    unsafe {
        let m = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
        println!("unlockpt {} {}", libc::grantpt(m), libc::unlockpt(m));
        let mut name = [0 as c_char; 64];
        println!(
            "ptsname_r {} {}",
            libc::ptsname_r(m, name.as_mut_ptr(), 64),
            text(name.as_ptr()).starts_with("/dev/pts/")
        );
        println!(
            "ptsname_r, small: {}",
            libc::ptsname_r(m, name.as_mut_ptr(), 3)
        );
        libc::ptsname_r(m, name.as_mut_ptr(), 64);
        let s = libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
        let mut other = [0 as c_char; 64];
        println!(
            "ttyname_r {} {}",
            libc::ttyname_r(s, other.as_mut_ptr(), 64),
            text(other.as_ptr()) == text(name.as_ptr())
        );
        println!(
            "ttyname_r, wrong: {}",
            libc::ttyname_r(libc::open(c"/dev/null".as_ptr(), 0), other.as_mut_ptr(), 64)
        );
        println!("isatty {} {}", libc::isatty(s), libc::isatty(-1));
        let (mut a, mut b) = (-1, -1);
        let r = libc::openpty(
            &raw mut a,
            &raw mut b,
            other.as_mut_ptr(),
            null(),
            &libc::winsize {
                ws_row: 5,
                ws_col: 7,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        );
        let mut w: libc::winsize = std::mem::zeroed();
        libc::ioctl(b, libc::TIOCGWINSZ, &raw mut w);
        println!(
            "openpty {r} {} {} {} {}",
            libc::isatty(b),
            text(other.as_ptr()).starts_with("/dev/pts/"),
            w.ws_row,
            w.ws_col
        );
        let mut t: libc::termios = std::mem::zeroed();
        println!(
            "tcgetattr {} {:o} {:o} {:o} {:o} {:?}",
            libc::tcgetattr(s, &raw mut t),
            t.c_iflag,
            t.c_oflag,
            t.c_cflag & !libc::CIBAUD,
            t.c_lflag,
            &t.c_cc[..17]
        );
        libc::cfmakeraw(&raw mut t);
        println!(
            "tcsetattr {}",
            libc::tcsetattr(s, libc::TCSANOW, &raw const t)
        );
        libc::tcgetattr(s, &raw mut t);
        println!(
            "raw {:o} {:o} {:o} {:o} {:?}",
            t.c_iflag,
            t.c_oflag,
            t.c_cflag & !libc::CIBAUD,
            t.c_lflag,
            &t.c_cc[..17]
        );
    }
}

fn network() {
    unsafe {
        println!(
            "if_nametoindex lo: {}",
            libc::if_nametoindex(c"lo".as_ptr())
        );
        clear();
        println!(
            "if_nametoindex: {} {}",
            libc::if_nametoindex(c"nonexistent0".as_ptr()),
            errno()
        );
        let mut b = [0 as c_char; libc::IF_NAMESIZE];
        println!(
            "if_indextoname: {}",
            text(libc::if_indextoname(1, b.as_mut_ptr()))
        );
        clear();
        println!(
            "if_indextoname: {} {}",
            libc::if_indextoname(999_999, b.as_mut_ptr()).is_null(),
            errno()
        );
        for (node, service, family, kind, flags) in [
            ("127.0.0.1", "80", 0, 0, 0),
            ("::1", "", 0, libc::SOCK_STREAM, 0),
            ("localhost", "5", libc::AF_INET, libc::SOCK_DGRAM, 0),
            ("fe80::1%lo", "1", 0, libc::SOCK_STREAM, 0),
            ("name.invalid", "1", 0, 0, libc::AI_NUMERICHOST),
            ("::1", "1", libc::AF_INET, libc::SOCK_STREAM, 0),
            ("", "7", 0, libc::SOCK_STREAM, libc::AI_PASSIVE),
            ("", "7", 0, libc::SOCK_STREAM, 0),
            ("1.2.3.4", "no", 0, libc::SOCK_STREAM, libc::AI_NUMERICSERV),
            ("1.2.3.4", "1", 99, 0, 0),
            ("1.2.3.4", "1", 0, libc::SOCK_STREAM, libc::AI_CANONNAME),
        ] {
            let mut hints: libc::addrinfo = std::mem::zeroed();
            (hints.ai_family, hints.ai_socktype, hints.ai_flags) = (family, kind, flags);
            let (n, s) = (c(node), c(service));
            let p = |t: &CString| if t.is_empty() { null() } else { t.as_ptr() };
            let mut r = null_mut();
            let e = libc::getaddrinfo(p(&n), p(&s), &raw const hints, &raw mut r);
            let mut found = Vec::new();
            let mut a = r;
            while e == 0 && !a.is_null() {
                let (mut host, mut port) = ([0 as c_char; 100], [0 as c_char; 20]);
                let g = libc::getnameinfo(
                    (*a).ai_addr,
                    (*a).ai_addrlen,
                    host.as_mut_ptr(),
                    100,
                    port.as_mut_ptr(),
                    20,
                    libc::NI_NUMERICHOST | libc::NI_NUMERICSERV,
                );
                found.push(format!(
                    "{g} {} {} {} {} {} {}",
                    (*a).ai_family,
                    (*a).ai_socktype,
                    (*a).ai_protocol,
                    text(host.as_ptr()),
                    text(port.as_ptr()),
                    text((*a).ai_canonname)
                ));
                a = (*a).ai_next;
            }
            println!(
                "getaddrinfo {node:?} {service:?}: {e} {} {found:?}",
                if e == 0 {
                    String::new()
                } else {
                    text(libc::gai_strerror(e))
                }
            );
            if e == 0 {
                libc::freeaddrinfo(r);
            }
        }
    }
}

fn interfaces() {
    unsafe {
        let mut all = null_mut();
        println!("getifaddrs {}", libc::getifaddrs(&raw mut all));
        let mut i = all;
        while !i.is_null() {
            let show = |a: *const libc::sockaddr| {
                if a.is_null() {
                    return "none".to_owned();
                }
                let len = match i32::from((*a).sa_family) {
                    libc::AF_INET => 16,
                    libc::AF_INET6 => 28,
                    _ => {
                        let l = &*a.cast::<libc::sockaddr_ll>();
                        return format!(
                            "{} {} {:?}",
                            l.sll_ifindex,
                            l.sll_hatype,
                            &l.sll_addr[..usize::from(l.sll_halen).min(8)]
                        );
                    }
                };
                let mut host = [0 as c_char; 100];
                libc::getnameinfo(
                    a,
                    len,
                    host.as_mut_ptr(),
                    100,
                    null_mut(),
                    0,
                    libc::NI_NUMERICHOST,
                );
                text(host.as_ptr())
            };
            println!(
                "{} {:x}: {}, {}, {}",
                text((*i).ifa_name),
                (*i).ifa_flags,
                show((*i).ifa_addr),
                show((*i).ifa_netmask),
                show((*i).ifa_ifu)
            );
            i = (*i).ifa_next;
        }
        libc::freeifaddrs(all);
        let all = libc::if_nameindex();
        let mut i = all;
        while (*i).if_index != 0 {
            println!("if_nameindex {} {}", (*i).if_index, text((*i).if_name));
            i = i.add(1);
        }
        libc::if_freenameindex(all);
    }
}

/// A name server for the names below, at 127.0.0.1. Only in a network namespace, see tests/compare.nu.
fn name_server() {
    use std::io::{Read, Write};
    fn name(s: &str) -> Vec<u8> {
        let mut v: Vec<u8> = s
            .split('.')
            .flat_map(|l| [&[l.len() as u8], l.as_bytes()].concat())
            .collect();
        v.push(0);
        v
    }
    fn record(owner: &[u8], kind: u8, data: &[u8]) -> Vec<u8> {
        [
            owner,
            &[
                0,
                kind,
                0,
                1,
                0,
                0,
                0,
                60,
                (data.len() >> 8) as u8,
                data.len() as u8,
            ],
            data,
        ]
        .concat()
    }
    /// `None` for no answer at all.
    fn answer(q: &[u8], stream: bool) -> Option<Vec<u8>> {
        let end = 12 + q[12..].iter().position(|b| *b == 0)? + 1;
        let kind = q[end + 1];
        let mut asked = String::new();
        let mut at = 12;
        while q[at] != 0 {
            let n = usize::from(q[at]);
            asked += &format!("{}.", String::from_utf8_lossy(&q[at + 1..at + 1 + n]));
            at += n + 1;
        }
        let me: &[u8] = &[0xc0, 12];
        let four = |i: u8| record(me, 1, &[192, 0, 2, i]);
        let six = |i: u8| {
            record(
                me,
                28,
                &[0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, i],
            )
        };
        let (mut code, mut flags, mut more) = (0, 0x80, 0_u8);
        let alias = |from: &str, to: &str| record(&name(from), 5, &name(to));
        let raw = |owner: &[u8], kind: u8, class: u8, len: u16, data: &[u8]| {
            [
                owner,
                &[0, kind, 0, class, 0, 0, 0, 60],
                &len.to_be_bytes()[..],
                data,
            ]
            .concat()
        };
        let records: Vec<Vec<u8>> =
            match (asked.trim_end_matches('.').to_lowercase().as_str(), kind) {
                ("a.test" | "short.test", 1) => vec![four(1), four(2)],
                ("a.test" | "short.test", 28) => vec![six(1)],
                ("only4.test", 1) => vec![four(4)],
                ("alias.test", 1) => {
                    let real = name("real.test");
                    vec![record(me, 5, &real), record(&real, 1, &[192, 0, 2, 9])]
                }
                ("big.test", 1) if stream => (1..40).map(four).collect(),
                ("big.test", 1) => {
                    flags = 0x82;
                    vec![four(1)]
                }
                ("loop.test", 1) => vec![alias("loop.test", "loop.test")],
                ("round.test", 1) => {
                    vec![alias("round.test", "b.test"), alias("b.test", "round.test")]
                }
                ("chain.test", 1) => vec![
                    alias("chain.test", "b.test"),
                    alias("b.test", "c.test"),
                    alias("c.test", "d.test"),
                    record(&name("d.test"), 1, &[192, 0, 2, 20]),
                ],
                ("backwards.test", 1) => vec![
                    record(&name("c.test"), 1, &[192, 0, 2, 21]),
                    alias("b.test", "c.test"),
                    alias("backwards.test", "b.test"),
                ],
                ("dangling.test", 1) => vec![alias("dangling.test", "nowhere.test")],
                ("foreign.test", 1) => vec![record(&name("other.test"), 1, &[192, 0, 2, 22])],
                ("mixed.test", 1) => {
                    vec![record(&name("other.test"), 1, &[192, 0, 2, 23]), four(24)]
                }
                ("five.test", 1) => vec![raw(me, 1, 1, 5, &[192, 0, 2, 25, 1]), four(26)],
                ("three.test", 1) => vec![raw(me, 1, 1, 3, &[192, 0, 2])],
                ("short-record.test", 1) => vec![four(27), raw(me, 1, 1, 400, &[192, 0, 2, 28])],
                ("class.test", 1) => vec![raw(me, 1, 3, 4, &[192, 0, 2, 29]), four(30)],
                ("signed.test", 1) => vec![
                    four(31),
                    record(me, 46, &[7; 40]),
                    record(me, 16, b"\x04text"),
                    four(32),
                ],
                ("pointer.test", 1) => {
                    // The name of the record leads to itself.
                    let at = end + 4;
                    vec![raw(
                        &[0xc0 | (at >> 8) as u8, at as u8],
                        1,
                        1,
                        4,
                        &[192, 0, 2, 33],
                    )]
                }
                ("far.test", 1) => vec![raw(&[0xff, 0xff], 1, 1, 4, &[192, 0, 2, 34])],
                ("count.test", 1) => {
                    more = 5;
                    vec![four(35)]
                }
                ("many.test", 1) if stream => (1..=250).map(four).collect(),
                ("many.test", 1) => {
                    flags = 0x82;
                    vec![]
                }
                ("long.test", 1) => (1..=60).map(four).collect(),
                ("cut.test", 1) => {
                    flags = 0x82;
                    vec![four(36)]
                }
                ("wild*.test" | "under_score.test", 1) => vec![four(37)],
                ("odd-alias.test", 1) => vec![
                    alias("odd-alias.test", "we ird.test"),
                    record(&name("we ird.test"), 1, &[192, 0, 2, 38]),
                ],
                ("only6.test", 28) => vec![six(6)],
                ("half.test", 1) => vec![four(39)],
                ("half.test", 28) => {
                    code = 2;
                    vec![]
                }
                ("gone-with.test", 1) => {
                    code = 3;
                    vec![four(40)]
                }
                ("refused.test", _) => {
                    code = 5;
                    vec![]
                }
                ("empty.test", _) => vec![],
                (n, _)
                    if n != "missing.test"
                        && n.ends_with(".test")
                        && !n.trim_end_matches(".test").contains(['.', 'l']) =>
                {
                    vec![]
                }
                ("4.2.0.192.in-addr.arpa", 12) => vec![record(me, 12, &name("name.test"))],
                ("only4.test" | "alias.test" | "big.test", _) => vec![],
                ("silent.test", _) => return None,
                ("broken.test", _) => {
                    code = 2;
                    vec![]
                }
                _ => {
                    code = 3;
                    vec![]
                }
            };
        let mut a = q[..2].to_vec();
        a.extend([
            flags | 1,
            0x80 | code,
            0,
            1,
            0,
            records.len() as u8 + more,
            0,
            0,
            0,
            0,
        ]);
        a.extend(&q[12..end + 4]);
        a.extend(records.concat());
        Some(a)
    }
    let udp = std::net::UdpSocket::bind("127.0.0.1:53").unwrap();
    let tcp = std::net::TcpListener::bind("127.0.0.1:53").unwrap();
    std::thread::spawn(move || {
        let mut b = [0; 1500];
        while let Ok((n, from)) = udp.recv_from(&mut b) {
            if let Some(a) = answer(&b[..n], false) {
                // What somebody sends who does not know the question comes first.
                let mut wrong = a.clone();
                wrong[0] ^= 1;
                let _ = udp.send_to(&wrong, from);
                let _ = udp.send_to(&a, from);
            }
        }
    });
    std::thread::spawn(move || {
        for s in tcp.incoming() {
            let Ok(mut s) = s else { continue };
            std::thread::spawn(move || {
                let mut n = [0; 2];
                while s.read_exact(&mut n).is_ok() {
                    let mut q = vec![0; usize::from(u16::from_be_bytes(n))];
                    s.read_exact(&mut q).unwrap();
                    if let Some(a) = answer(&q, true) {
                        s.write_all(&[&(a.len() as u16).to_be_bytes()[..], &a].concat())
                            .unwrap();
                    }
                }
            });
        }
    });
}

fn names() {
    name_server();
    for name in [
        "loop.test",
        "round.test",
        "chain.test",
        "backwards.test",
        "dangling.test",
        "foreign.test",
        "mixed.test",
        "five.test",
        "three.test",
        "short-record.test",
        "class.test",
        "signed.test",
        "pointer.test",
        "far.test",
        "count.test",
        "many.test",
        "long.test",
        "cut.test",
        "wild*.test",
        "under_score.test",
        "odd-alias.test",
        "only6.test",
        "half.test",
        "gone-with.test",
        "refused.test",
        "empty.test",
        "a.test",
        "A.TEST.",
        "short",
        "only4.test",
        "alias.test",
        "big.test",
        "missing.test",
        "broken.test",
        "silent.test",
        "in-hosts",
        "a..b",
        &"l".repeat(70),
    ] {
        for family in [0, libc::AF_INET, libc::AF_INET6] {
            // glibc says something else for one family, by the last domain that it has tried, and takes other classes if it asks for both families.
            if family != 0 && ["broken.test", "silent.test", "refused.test"].contains(&name)
                || family == 0 && name == "class.test"
            {
                continue;
            }
            let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
            (hints.ai_family, hints.ai_socktype) = (family, libc::SOCK_STREAM);
            let mut r = null_mut();
            let e = unsafe {
                libc::getaddrinfo(
                    c(name).as_ptr(),
                    c"1".as_ptr(),
                    &raw const hints,
                    &raw mut r,
                )
            };
            let mut found = Vec::new();
            let mut a = r;
            while e == 0 && !a.is_null() {
                let mut host = [0 as c_char; 100];
                unsafe {
                    libc::getnameinfo(
                        (*a).ai_addr,
                        (*a).ai_addrlen,
                        host.as_mut_ptr(),
                        100,
                        null_mut(),
                        0,
                        libc::NI_NUMERICHOST,
                    );
                    found.push(text(host.as_ptr()));
                    a = (*a).ai_next;
                }
            }
            // Which one comes first depends on the network.
            found.sort();
            println!("{name} {family}: {e} {found:?}");
            if e == 0 {
                unsafe { libc::freeaddrinfo(r) };
            }
        }
    }
    for service in [
        "http", "www", "domain", "ntp", "no-such", "HTTP", "-1", "0x50",
    ] {
        for kind in [0, libc::SOCK_STREAM, libc::SOCK_DGRAM, libc::SOCK_RAW] {
            let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
            hints.ai_socktype = kind;
            let mut r = null_mut();
            let e = unsafe {
                libc::getaddrinfo(
                    c"192.0.2.1".as_ptr(),
                    c(service).as_ptr(),
                    &raw const hints,
                    &raw mut r,
                )
            };
            let mut found = Vec::new();
            let mut a = r;
            while e == 0 && !a.is_null() {
                unsafe {
                    let s = &*(*a).ai_addr.cast::<libc::sockaddr_in>();
                    let mut name = [0 as c_char; 32];
                    let flags = if (*a).ai_socktype == libc::SOCK_DGRAM {
                        libc::NI_DGRAM
                    } else {
                        0
                    };
                    libc::getnameinfo(
                        (*a).ai_addr,
                        16,
                        null_mut(),
                        0,
                        name.as_mut_ptr(),
                        32,
                        flags,
                    );
                    found.push((
                        (*a).ai_socktype,
                        (*a).ai_protocol,
                        u16::from_be(s.sin_port),
                        text(name.as_ptr()),
                    ));
                    a = (*a).ai_next;
                }
            }
            println!("{service} {kind}: {e} {found:?}");
            if e == 0 {
                unsafe { libc::freeaddrinfo(r) };
            }
        }
    }
    for ip in ["192.0.2.4", "192.0.2.5", "192.0.2.77"] {
        let ip: std::net::Ipv4Addr = ip.parse().unwrap();
        let mut a: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        a.sin_family = libc::AF_INET as u16;
        a.sin_addr.s_addr = u32::from_ne_bytes(ip.octets());
        let mut host = [0 as c_char; 100];
        for flags in [0, libc::NI_NAMEREQD] {
            let e = unsafe {
                libc::getnameinfo(
                    (&raw const a).cast(),
                    16,
                    host.as_mut_ptr(),
                    100,
                    null_mut(),
                    0,
                    flags,
                )
            };
            println!(
                "{ip}: {e} {}",
                if e == 0 {
                    unsafe { text(host.as_ptr()) }
                } else {
                    String::new()
                }
            );
        }
    }
}

fn main() {
    let zones = [
        "UTC",
        "Europe/Copenhagen",
        "America/New_York",
        "America/Sao_Paulo",
        "Asia/Tehran",
        "Asia/Kolkata",
        "Australia/Lord_Howe",
        "Africa/Casablanca",
        "Europe/Dublin",
        "Pacific/Apia",
        "Antarctica/Troll",
        "CET-1CEST,M3.5.0,M10.5.0/3",
        "<-03>3<-02>,M3.5.0/-2,M10.5.0/-1",
        "EST5EDT",
        "UTC0",
        "XYZ-5:30",
        "",
        "No/Such/Zone",
        ":Europe/Berlin",
        "NZST-12NZDT,M9.5.0,M4.1.0/3",
        "AAA3BBB,J60,300/25",
        "AAA3BBB,J60",
        "AAA3BBB,",
        "AAA3BBB,J60,",
    ];
    let part = std::env::args().nth(1).unwrap_or_default();
    let dir = std::env::args().nth(2).unwrap_or_default();
    let run = |name: &str, f: &dyn Fn()| {
        if part.is_empty() || part == name {
            println!("== {name}");
            f();
        }
    };
    run("memory", &memory);
    run("numbers", &numbers);
    run("mathematics", &mathematics);
    run("printing", &printing);
    run("time", &|| time(&zones, 20_000));
    run("zones", &all_zones);
    run("lines of time", &lines_of_time);
    run("parsing", &parsing_time);
    run("patterns", &patterns);
    run("environment", &environment);
    run("locales", &locales);
    run("characters", &characters);
    run("users", &users);
    run("signals", &signals);
    run("errors", &errors);
    run("processes", &processes);
    run("terminals", &terminals);
    run("network", &network);
    run("interfaces", &interfaces);
    run("allocations", &allocations);
    run("threads", &threads);
    if part == "names" {
        run("names", &names);
    }
    if !dir.is_empty() {
        run("files", &|| files(&dir));
    }
}
