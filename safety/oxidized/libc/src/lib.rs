//! A C library in Rust, as an archive that takes the place of `libc.a` when a program is linked statically. See ../ARCHITECTURE.md.
//!
//! Every exported function has the name, the interface and the contract of glibc's, which is what a caller has to keep to for each of them to be
//! sound. System calls get their arguments as they are: a flag or an option that is newer than this library works.
#![no_std]
// Or else the loop in memcpy() becomes a call of memcpy().
#![no_builtins]
#![feature(thread_local)]
#![allow(internal_features, clippy::missing_safety_doc)]

// The place of libgcc_eh: `_Unwind_RaiseException()` and what else Rust needs for panics and backtraces.
extern crate unwinding;

mod arch;
mod calls;
mod dl;
mod env;
mod errno;
mod fs;
mod glob;
mod iconv;
mod ipc;
mod locale;
mod malloc;
mod math;
mod mem;
mod net;
mod passwd;
mod printf;
mod process;
mod resolve;
mod signal;
mod spawn;
mod start;
mod stdio;
mod strtod;
mod sync;
mod sysconf;
mod terminal;
mod texts;
mod thread;
mod time;
mod tz;
mod util;
mod utmp;
mod vdso;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    let mut line = util::Line::new();
    let _ = core::fmt::write(&mut line, format_args!("libc: {info}\n"));
    line.write_to(2);
    process::die()
}
