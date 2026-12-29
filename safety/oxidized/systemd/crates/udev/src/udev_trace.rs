//! `src/udev/udev-trace.h`: places in udevd that perf, bpftrace, SystemTap and gdb find by name. The format is that of `<sys/sdt.h>`, a file
//! in the public domain (CC0): a place is a "nop" that a tracer replaces, and an ELF note says where it is and where its arguments
//! are.
//!
//! Unlike upstream's they have a semaphore, a counter that a tracer increments. Our strings do not end with a NUL byte, and only when
//! somebody wants them there are copies that do.

use std::ffi::{CString, c_char};
use std::ptr::null;

use sd_device::Device;

/// What all trace points have as arguments: action, sysname, syspath and subsystem. NULL for what the device does not have.
pub(crate) struct Strings([Option<CString>; 4]);

impl Strings {
    pub(crate) fn new(dev: &Device) -> Self {
        let c = |s: &str| CString::new(s).ok();
        Self([
            dev.action().ok().and_then(|a| c(a.as_str())),
            dev.sysname().ok().and_then(|s| c(&s)),
            c(&dev.syspath()),
            dev.subsystem().ok().and_then(|s| c(&s)),
        ])
    }

    /// Valid as long as this is.
    pub(crate) fn pointers(&self) -> [*const c_char; 4] {
        let pointer = |s: &Option<CString>| s.as_ref().map_or(null(), |s| s.as_ptr());
        self.0.each_ref().map(pointer)
    }
}

/// Assembler in which registers are named like in notes that a compiler for C makes, with "%" on x86.
#[cfg(target_arch = "x86_64")]
macro_rules! trace_asm {
    ($($t:tt)*) => { core::arch::asm!($($t)*, options(att_syntax)) };
}
#[cfg(not(target_arch = "x86_64"))]
macro_rules! trace_asm {
    ($($t:tt)*) => { core::arch::asm!($($t)*) };
}

/// An argument of 4 bytes.
#[cfg(target_arch = "x86_64")]
macro_rules! trace_number {
    ($sign:literal) => {
        concat!(" ", $sign, "4@{n:e}")
    };
}
#[cfg(not(target_arch = "x86_64"))]
macro_rules! trace_number {
    ($sign:literal) => {
        concat!(" ", $sign, "4@{n:w}")
    };
}

/// `DEVICE_TRACE_POINT()`, with what a trace point has in addition: a text, a text and a number, or `pid` and a number.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
macro_rules! device_trace_point {
    ($name:ident, $dev:expr) => {
        $crate::udev_trace::device_trace_point!(@ $name, $dev, [], [""], [])
    };
    ($name:ident, $dev:expr, $text:expr) => {
        $crate::udev_trace::device_trace_point!(@ $name, $dev, [text $text], [" 8@{t}"], [
            t = in(reg) text.as_ptr(),
        ])
    };
    ($name:ident, $dev:expr, $text:expr, $number:expr) => {
        $crate::udev_trace::device_trace_point!(@ $name, $dev, [text $text],
            [" 8@{t}", $crate::udev_trace::trace_number!("")], [
            t = in(reg) text.as_ptr(),
            n = in(reg) $number,
        ])
    };
    ($name:ident, $dev:expr, pid $pid:expr) => {
        $crate::udev_trace::device_trace_point!(@ $name, $dev, [], [$crate::udev_trace::trace_number!("-")], [
            n = in(reg) $pid,
        ])
    };
    (@ $name:ident, $dev:expr, [$($t:ident $text:expr)?], [$($arguments:expr),*], [$($operands:tt)*]) => {{
        // Tracers want it to be in this section.
        #[unsafe(link_section = ".probes")]
        static SEMAPHORE: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
        // SAFETY: a number that is always there. "Volatile", since the compiler sees nobody who changes it.
        if unsafe { SEMAPHORE.as_ptr().read_volatile() } != 0 {
            let strings = $crate::udev_trace::Strings::new($dev);
            let [a, b, c, d] = strings.pointers();
            $(let $t = std::ffi::CString::new(&*$text).unwrap_or_default();)?
            // SAFETY: a "nop" that has no effect for us, whatever a tracer puts there.
            #[expect(named_asm_labels, reason = "the linker needs a name, and the .ifndef is for copies of the code")]
            unsafe {
                $crate::udev_trace::trace_asm!(
                    "990: nop",
                    // The linker keeps the note where it keeps the function. Without "o" it is the other way round, and
                    // programs that only use a part of this crate have all of udevd in them.
                    concat!(".ifndef .Ludev_trace_", stringify!($name)),
                    concat!(".Ludev_trace_", stringify!($name), ":"),
                    ".endif",
                    concat!(".pushsection .note.stapsdt,\"o\",\"note\",.Ludev_trace_", stringify!($name)),
                    ".balign 4",
                    ".4byte 992f-991f, 994f-993f, 3",
                    r#"991: .asciz "stapsdt""#,
                    "992: .balign 4",
                    "993: .8byte 990b, _.stapsdt.base, {semaphore}",
                    r#".asciz "udev""#,
                    concat!(".asciz \"", stringify!($name), "\""),
                    concat!(".asciz \"8@{a} 8@{b} 8@{c} 8@{d}", $($arguments,)* "\""),
                    "994: .balign 4",
                    ".popsection",
                    ".ifndef _.stapsdt.base",
                    r#".pushsection .stapsdt.base,"aG","progbits",.stapsdt.base,comdat"#,
                    ".weak _.stapsdt.base",
                    ".hidden _.stapsdt.base",
                    "_.stapsdt.base: .space 1",
                    ".size _.stapsdt.base, 1",
                    ".popsection",
                    ".endif",
                    semaphore = sym SEMAPHORE,
                    a = in(reg) a,
                    b = in(reg) b,
                    c = in(reg) c,
                    d = in(reg) d,
                    $($operands)*
                    options(readonly, nostack, preserves_flags)
                )
            }
        }
    }};
}

/// Nobody has looked up how registers are named on others.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
macro_rules! device_trace_point {
    ($($t:tt)*) => {};
}

pub(crate) use device_trace_point;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) use {trace_asm, trace_number};

#[cfg(test)]
#[path = "tests/udev_trace.rs"]
mod tests;
